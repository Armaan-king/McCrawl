"""The judge: the chance, from 0 to 1, that a saved page is good (a rating of 2 or 3).

    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py train   # learn from the rated pages, save data/judge.npz
    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py test    # the locked test: runs once, then shows the saved result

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
from datetime import date
from pathlib import Path

import numpy as np
import torch
from transformers import AutoModelForSequenceClassification, AutoTokenizer

from compare import auc, user_split
from score import MODEL, REVISION

CHUNK, CHUNKS = 510, 4            # tokens per chunk (512 minus [CLS] and [SEP]), chunks read per page
L2, STEPS, RATE = 1.0, 2000, 0.05  # the head's penalty, gradient steps and step size
CLAUDE = Path("data/claude_ratings.jsonl")
JUDGE = Path("data/judge.npz")
RESULT = Path("data/judge_test.json")


def page_rows(urls):
    """{url: row of data/pages.jsonl} for these urls."""
    rows = {}
    for line in open("data/pages.jsonl"):
        row = json.loads(line)
        if row["url"] in urls:
            rows[row["url"]] = row
    return rows


def features(texts):
    """1,536 features per text: the average and the maximum of its chunks' [CLS] vectors."""
    tok = AutoTokenizer.from_pretrained(MODEL, revision=REVISION)
    device = "cuda" if torch.cuda.is_available() else "cpu"
    model = AutoModelForSequenceClassification.from_pretrained(MODEL, revision=REVISION).to(device).eval()
    out = []
    with torch.inference_mode():
        for text in texts:
            ids = tok(text, add_special_tokens=False, verbose=False)["input_ids"]
            chunks = [ids[i:i + CHUNK] for i in range(0, max(1, len(ids)), CHUNK)][:CHUNKS]
            batch = tok.pad({"input_ids": [[tok.cls_token_id] + c + [tok.sep_token_id] for c in chunks]},
                            return_tensors="pt").to(device)
            cls = model(**batch, output_hidden_states=True).hidden_states[-1][:, 0]
            cls = torch.nn.functional.normalize(cls, dim=-1).float().cpu().numpy()
            out.append(np.r_[cls.mean(0), cls.max(0)])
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


if __name__ == "__main__":
    commands = {"train": train, "test": test}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    commands[sys.argv[1]]()
