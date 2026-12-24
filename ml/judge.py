"""The judge: the chance, from 0 to 1, that a saved page is good (a rating of 2 or 3).

    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py train   # learn from the rated pages, save data/judge.npz
    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py test    # the locked test: runs once, then shows the saved result
    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py score   # every scored page -> data/judge_scores.jsonl, {url, p}
    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py score PAGES OUT   # the same for another crawl's pages (ml/score.py's output)

How it works. The FineWeb-Edu encoder, frozen, reads the page's main text in chunks of 510 tokens, the
first 4 chunks at most. Each chunk gives a summary of 768 numbers (the last layer's [CLS] vector, scaled
to length 1); the average and the maximum over the chunks make 1,536 features per page. A logistic
regression on those features gives the chance that the page is good. Only that last step is trained.

Training pages: the user's dev pages with the user's ratings, and Claude's `new` pages with Claude's
(data/claude_ratings.jsonl; a later answer replaces an earlier one). The locked test pages, and every
page on a test site, are never trained on: training stops if one turns up.
"""
import json
import random
import sys
import warnings
from datetime import date
from pathlib import Path

# The libraries' chatter, as in search.py: urllib3's note that it can't use SOCKS proxies (none are
# used), the "Loading weights" bars, and notes the Hugging Face Hub sends. Errors still show.
warnings.filterwarnings("ignore", message="SOCKS support")
import numpy as np  # noqa: E402
import torch  # noqa: E402
from transformers import AutoModelForSequenceClassification, AutoTokenizer  # noqa: E402

from compare import auc, user_split  # noqa: E402
from score import MODEL, REVISION  # noqa: E402 (it quiets the Hub and the bars too)

CHUNK, CHUNKS = 510, 4            # tokens per chunk (512 minus [CLS] and [SEP]), chunks read per page
L2, STEPS, RATE = 1.0, 2000, 0.05  # the head's penalty, gradient steps and step size
PAGES = Path("data/pages.jsonl")
CLAUDE = Path("data/claude_ratings.jsonl")
JUDGE = Path("data/judge.npz")
RESULT = Path("data/judge_test.json")
SCORES = Path("data/judge_scores.jsonl")


def page_rows(urls):
    """{url: row of data/pages.jsonl} for these urls."""
    rows = {}
    for line in PAGES.open():
        row = json.loads(line)
        if row["url"] in urls:
            rows[row["url"]] = row
    return rows


def features(texts, group=1024, batch=64):
    """1,536 features per text: the average and the maximum of its chunks' [CLS] vectors.
    Texts go in groups; within a group, chunks of many texts share a batch, shortest first (little padding)."""
    tok = AutoTokenizer.from_pretrained(MODEL, revision=REVISION)
    device = "cuda" if torch.cuda.is_available() else "cpu"
    encoder = AutoModelForSequenceClassification.from_pretrained(MODEL, revision=REVISION).base_model.to(device).eval()
    out = []
    for start in range(0, len(texts), group):
        if len(texts) > group:
            print(f"\r  {start:,} of {len(texts):,} pages", end="", flush=True)
        chunks, counts = [], []
        for ids in tok(texts[start:start + group], add_special_tokens=False, truncation=True,
                       max_length=CHUNK * CHUNKS)["input_ids"]:
            starts = range(0, max(1, len(ids)), CHUNK)
            chunks += [[tok.cls_token_id] + ids[i:i + CHUNK] + [tok.sep_token_id] for i in starts]
            counts.append(len(starts))
        cls = np.zeros((len(chunks), encoder.config.hidden_size), np.float32)
        order = sorted(range(len(chunks)), key=lambda k: len(chunks[k]))
        with torch.inference_mode():
            for at in range(0, len(order), batch):
                ks = order[at:at + batch]
                x = tok.pad({"input_ids": [chunks[k] for k in ks]}, return_tensors="pt").to(device)
                v = encoder(**x).last_hidden_state[:, 0]
                cls[ks] = torch.nn.functional.normalize(v, dim=-1).float().cpu().numpy()
        out += [np.r_[c.mean(0), c.max(0)] for c in np.split(cls, np.cumsum(counts)[:-1])]
    if len(texts) > group:
        print(f"\r  {len(texts):,} of {len(texts):,} pages")
    return np.array(out)


def fit(X, y):
    """Logistic regression by gradient descent on standardised features; the L2 penalty spares the bias."""
    mu, sd = X.mean(0), X.std(0) + 1e-6
    Z = np.c_[np.ones(len(X)), (X - mu) / sd]
    w = np.zeros(Z.shape[1])
    for _ in range(STEPS):
        p = 1 / (1 + np.exp(-Z @ w))
        w -= RATE * (Z.T @ (p - y) / len(y) + L2 * np.r_[0, w[1:]])
    return mu, sd, w


def predict(head, X):
    """The chance of good, 0-1, for each row of X."""
    mu, sd, w = head
    return 1 / (1 + np.exp(-(np.c_[np.ones(len(X)), (X - mu) / sd] @ w)))


def training_set():
    """The training pages, each {url, host, text, rating, who}; stops if one is a locked test page or site."""
    user, dev, test, test_hosts = user_split()
    claude = {}
    for r in map(json.loads, CLAUDE.open()):
        if r["set"] == "new":
            claude[r["url"]] = r["rating"]
    who = {**{u: "claude" for u in claude}, **{u: "user" for u in dev}}
    rating = {**claude, **{u: user[u] for u in dev}}  # the user's rating wins if both rated a page
    pages = page_rows(set(rating))
    rows = [{"url": u, "host": pages[u]["host"], "text": pages[u]["text"], "rating": rating[u], "who": who[u]}
            for u in sorted(rating)]
    leaks = [r["url"] for r in rows if r["url"] in test or r["host"] in test_hosts]
    if leaks:
        sys.exit(f"stopped: {len(leaks)} training page(s) from the locked test set or its sites")
    return rows


def check(rows, X, y, seed=0):
    """AUC on the user's dev pages, 5 folds of whole sites. Every page on a held-out site, Claude's too,
    is left out of that fold's training, so no site is both trained and tested on."""
    dev = [i for i, r in enumerate(rows) if r["who"] == "user"]
    hosts = sorted({rows[i]["host"] for i in dev})
    random.Random(seed).shuffle(hosts)
    fold = {h: k % 5 for k, h in enumerate(hosts)}
    pred = {}
    for k in range(5):
        held = {h for h, f in fold.items() if f == k}
        train = [i for i, r in enumerate(rows) if r["host"] not in held]
        tested = [i for i in dev if rows[i]["host"] in held]
        pred.update(zip(tested, predict(fit(X[train], y[train]), X[tested])))
    return auc([(rows[i]["rating"], pred[i]) for i in dev])


def train():
    rows = training_set()
    n_user = sum(r["who"] == "user" for r in rows)
    y = np.array([r["rating"] >= 2 for r in rows], float)
    print(f"{len(rows)} training pages ({n_user} yours, {len(rows) - n_user} Claude's), {y.mean():.0%} good")
    X = features([r["text"] for r in rows])
    print(f"check, 5 folds of whole sites on your dev pages: AUC {check(rows, X, y):.3f} (expected about 0.92-0.93)")
    mu, sd, w = fit(X, y)
    np.savez(JUDGE, mu=mu, sd=sd, w=w, model=MODEL, revision=REVISION, chunk=CHUNK, chunks=CHUNKS)
    print(f"saved {JUDGE}")


def test():
    if RESULT.exists():
        sys.exit(f"the locked test has been run already (it runs once). Its result, {RESULT}:\n{RESULT.read_text()}")
    if not JUDGE.exists():
        sys.exit(f"no {JUDGE}: run `train` first")
    j = np.load(JUDGE)
    user, _, test_urls, test_hosts = user_split()
    urls = sorted(test_urls)
    pages = page_rows(test_urls)
    p = predict((j["mu"], j["sd"], j["w"]), features([pages[u]["text"] for u in urls]))
    truth = np.array([user[u] for u in urls])
    good, said = truth >= 2, p >= 0.5
    result = {"date": str(date.today()), "pages": len(urls), "sites": len(test_hosts), "good": int(good.sum()),
              "auc": round(auc(list(zip(truth, p))), 3),
              "agree_good_vs_not": round(float((good == said).mean()), 3),
              "precision": round(float((good & said).sum() / max(1, said.sum())), 3),
              "recall": round(float((good & said).sum() / max(1, good.sum())), 3)}
    RESULT.write_text(json.dumps(result, indent=1) + "\n")
    print(f"locked test, {result['pages']} pages on {result['sites']} sites ({result['good']} good):")
    print(f"  AUC {result['auc']:.3f}")
    print(f"  judge says good at p >= 0.5: agrees with you on good vs not {result['agree_good_vs_not']:.0%}, "
          f"precision {result['precision']:.0%}, recall {result['recall']:.0%}")
    print(f"saved {RESULT}; this test will not run again")


def score(pages=PAGES, out=SCORES):
    """The judge's chance of good for every page that has text to judge (skipped pages get no line)."""
    if not JUDGE.exists():
        sys.exit(f"no {JUDGE}: run `train` first")
    j = np.load(JUDGE)
    urls, texts = [], []
    for line in Path(pages).open():
        row = json.loads(line)
        if not row["skip"]:
            urls.append(row["url"])
            texts.append(row["text"])
    if not urls:
        sys.exit(f"no page with text to judge in {pages}")
    print(f"scoring {len(urls):,} pages")
    p = predict((j["mu"], j["sd"], j["w"]), features(texts))
    with Path(out).open("w") as f:
        for u, q in zip(urls, p):
            f.write(json.dumps({"url": u, "p": round(float(q), 4)}) + "\n")
    print(f"{(p >= 0.5).mean():.0%} judged good (p >= 0.5); saved {out}")


if __name__ == "__main__":
    commands = {"train": train, "test": test, "score": score}
    name, *paths = sys.argv[1:] or [""]
    if name not in commands or len(paths) not in ((0, 2) if name == "score" else (0,)):
        sys.exit(__doc__)
    commands[name](*paths)
