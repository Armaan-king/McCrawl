"""The link guesser: the chance that a link leads to a good page, from what the crawler sees before
downloading it.

    .venv/bin/python ml/guesser.py train   # learn from data/links.jsonl (training sites only), save data/guesser.npz
    .venv/bin/python ml/guesser.py test    # the locked test on the test sites: runs once, then shows the saved result
    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py compare   # the words alone vs adding a text encoder, on training sites

What it sees, per link (a row of data/links.jsonl, made by ml/links.py):
- the words of the link text ("a:", or "a:" alone if it has none), and of the target URL's site name
  ("h:"), path ("p:") and query ("q:");
- the target's file ending ("x:"), its path depth ("d:", 6 and more count as 6), whether it stays on
  the linking page's site ("s:same" / "s:other"), nofollow ("nofollow");
- the linking page's score from the judge (src_p), or a "no score" marker if that page was skipped.
A word is a run of ASCII letters and digits, lowercased. Each "kind:word" goes to one of BUCKETS slots,
FNV-1a (64-bit, of its UTF-8 bytes) modulo BUCKETS: no word list, so the crawler can do the same in Rust.

The model: logistic regression, trained with binary cross-entropy against the judge's p of the target
page (0 for a skipped page). Each target page counts once in all: its links share a weight of 1, so the
menus repeated on every page of a big site don't swamp the rest. Good means p >= 0.5.

Test sites, kept for step 6: whole sites (hosts) sorted, shuffled with random.Random(2028) and taken in
turn until they hold 20% of the target pages. They are written once to data/guesser_test_sites.txt and
read from there afterwards, so a rebuilt link table can't move them. A link is a test link if both its
pages are on test sites, a training link if neither is; links between the two are not used. Training
stops if a training link touches a test site. `test` scores the test links once, writes
data/guesser_test.json, and refuses to run again.

`compare` (an experiment, training sites only): does a pre-trained text encoder add to the words? Each
link's text and its URL's words ("blog example com posts why fsync") become vectors, from potion-base-8M
(static: the average of its word pieces' vectors) or all-MiniLM-L6-v2 (a 6-layer transformer, averaged
over its tokens), each as its authors use it, scaled to length 1. A network with one hidden layer reads
them, alone or added to the words' logistic regression, all without the linking page's score (the
version for the crawler). Scored like `train`'s check, for 3 different splits of the sites into folds.
"""
import json
import random
import re
import sys
from collections import Counter
from datetime import date
from pathlib import Path
from urllib.parse import urlsplit

import numpy as np
import torch

BUCKETS = 1 << 20                      # word slots; then one for the linking page's score, one for "no score"
SRC_P, SRC_NONE = BUCKETS, BUCKETS + 1
MAX_DEPTH = 6
L2, STEPS, RATE = 1e-4, 300, 0.05      # penalty on the weights (not the bias), full-batch Adam steps, step size
TEST_SHARE, TEST_SEED = 0.2, 2028
TOP = 0.2                              # the check's second number: share good among the top 20% of links
LINKS = Path("data/links.jsonl")
TEST_SITES = Path("data/guesser_test_sites.txt")
GUESSER = Path("data/guesser.npz")
RESULT = Path("data/guesser_test.json")
POTION = ("minishlab/potion-base-8M", "bf8b056651a2c21b8d2565580b8569da283cab23")
MINILM = ("sentence-transformers/all-MiniLM-L6-v2", "1110a243fdf4706b3f48f1d95db1a4f5529b4d41")
HIDDEN, NET_L2, NET_RATE = 256, 1e-4, 1e-3   # the network's hidden size, penalty and step size (same steps)
_slots = {}


def slot(token):
    """FNV-1a, 64-bit, of the token's UTF-8 bytes, modulo BUCKETS."""
    s = _slots.get(token)
    if s is None:
        h = 0xcbf29ce484222325
        for c in token.encode():
            h = ((h ^ c) * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
        s = _slots[token] = h % BUCKETS
    return s


def words(text):
    return [w.lower() for w in re.findall(r"[A-Za-z0-9]+", text)]


def host(url):
    return urlsplit(url).hostname or ""


def tokens(link):
    """The link's "kind:word" features, each once."""
    u = urlsplit(link["dst"])
    segs = [s for s in u.path.split("/") if s]
    last = segs[-1] if segs else ""
    t = {"a:" + w for w in words(link["anchor"])} or {"a:"}
    t |= {"h:" + w for w in words(u.hostname or "")} | {"p:" + w for w in words(u.path)} | {"q:" + w for w in words(u.query)}
    t |= {"x:" + (last.rsplit(".", 1)[1].lower() if "." in last else ""), f"d:{min(len(segs), MAX_DEPTH)}",
          "s:same" if u.hostname == urlsplit(link["src"]).hostname else "s:other"}
    if link["nofollow"]:
        t.add("nofollow")
    return t


def features(rows):
    """(slot, value, row) for every feature of every row, rows in order: each token 1, then the
    linking page's score, or 1 in the "no score" slot."""
    idx, val, row = [], [], []
    for i, r in enumerate(rows):
        ts = sorted(slot(t) for t in tokens(r))
        none = r["src_p"] is None
        idx += ts + [SRC_NONE if none else SRC_P]
        val += [1.0] * len(ts) + [1.0 if none else r["src_p"]]
        row += [i] * (len(ts) + 1)
    return np.array(idx), np.array(val, np.float32), np.array(row)


def take(F, keep):
    """The features of rows `keep` (sorted), renumbered from 0."""
    idx, val, row = F
    m = np.isin(row, keep)
    return idx[m], val[m], np.searchsorted(keep, row[m])


def without_src(F):
    idx, val, row = F
    return idx, np.where(idx >= BUCKETS, 0, val).astype(np.float32), row


def weights(rows):
    """1 / (links to the same target page): each target page counts once."""
    n = Counter(r["dst"] for r in rows)
    return np.array([1 / n[r["dst"]] for r in rows])


def fit(F, y, wt):
    """Logistic regression (w, b): full-batch Adam on the weighted cross-entropy, L2 on w but not b."""
    idx, val, row = F
    dev = "cuda" if torch.cuda.is_available() else "cpu"
    I, V = torch.as_tensor(idx, device=dev), torch.as_tensor(val, device=dev)
    off = torch.as_tensor(np.r_[0, np.cumsum(np.bincount(row, minlength=len(y)))[:-1]], device=dev)
    Y = torch.as_tensor(y, dtype=torch.float32, device=dev)
    W = torch.as_tensor(wt / wt.sum(), dtype=torch.float32, device=dev)
    w = torch.zeros(BUCKETS + 2, device=dev, requires_grad=True)
    b = torch.zeros((), device=dev, requires_grad=True)
    opt = torch.optim.Adam([w, b], lr=RATE)
    for _ in range(STEPS):
        opt.zero_grad()
        s = torch.nn.functional.embedding_bag(I, w[:, None], off, mode="sum", per_sample_weights=V)[:, 0] + b
        loss = (W * torch.nn.functional.binary_cross_entropy_with_logits(s, Y, reduction="none")).sum()
        (loss + L2 * (w * w).sum()).backward()
        opt.step()
    return w.detach().cpu().numpy(), b.item()


def predict(model, F, n):
    """The chance of a good target page for each of the n rows."""
    w, b = model
    idx, val, row = F
    return 1 / (1 + np.exp(-(b + np.bincount(row, weights=w[idx] * val, minlength=n))))


def auc(good, s, wt):
    """Weighted AUC: the chance that a good row outscores a row that isn't, rows drawn by weight; ties half."""
    order = np.argsort(s, kind="stable")
    s, good, wt = s[order], good[order], wt[order]
    start = np.unique(s, return_index=True)[1]
    pos = np.add.reduceat(wt * good, start)
    neg = np.add.reduceat(wt * ~good, start)
    return float((pos * (np.cumsum(neg) - neg / 2)).sum() / (pos.sum() * neg.sum()))


def top_share(good, s, wt, frac=TOP):
    """The weighted share of good rows among the highest-scored rows holding `frac` of the weight."""
    order = np.argsort(-s, kind="stable")
    cum = np.cumsum(wt[order])
    top = order[:np.searchsorted(cum, frac * cum[-1]) + 1]
    return float((wt[top] * good[top]).sum() / wt[top].sum())


def test_sites(rows):
    """The locked test sites: read from TEST_SITES, or chosen once and written there."""
    if TEST_SITES.exists():
        return set(TEST_SITES.read_text().split())
    pages = Counter(host(d) for d in {r["dst"] for r in rows})
    hosts = sorted(pages)
    random.Random(TEST_SEED).shuffle(hosts)
    chosen, n = set(), 0
    for h in hosts:
        if n >= TEST_SHARE * sum(pages.values()):
            break
        chosen.add(h)
        n += pages[h]
    TEST_SITES.write_text("".join(h + "\n" for h in sorted(chosen)))
    return chosen


def sides(rows, held):
    """(rows with neither page on a held site, rows with both pages on held sites)."""
    out, inside = [], []
    for i, r in enumerate(rows):
        k = (host(r["src"]) in held) + (host(r["dst"]) in held)
        if k == 0:
            out.append(i)
        elif k == 2:
            inside.append(i)
    return out, inside


def check(rows, F, y, seed=0):
    """5 folds of whole training sites, each fold's links scored by a model trained without its sites.
    {with src_p: (AUC, top share), without: ...} and the share of good target pages."""
    hosts = sorted({host(r["dst"]) for r in rows})
    random.Random(seed).shuffle(hosts)
    fold = {h: k % 5 for k, h in enumerate(hosts)}
    scored, pred = [], {True: [], False: []}
    for k in range(5):
        tr, te = sides(rows, {h for h, f in fold.items() if f == k})
        tr, te = np.array(tr), np.array(te)
        Ftr, Fte = take(F, tr), take(F, te)
        for src in (True, False):
            pick = (lambda f: f) if src else without_src
            model = fit(pick(Ftr), y[tr], weights([rows[i] for i in tr]))
            pred[src].append(predict(model, pick(Fte), len(te)))
        scored.append(te)
    te = np.concatenate(scored)
    wt, good = weights([rows[i] for i in te]), y[te] >= 0.5
    result = {src: (auc(good, np.concatenate(p), wt), top_share(good, np.concatenate(p), wt)) for src, p in pred.items()}
    return result, float((wt * good).sum() / wt.sum())


def train():
    rows = [json.loads(line) for line in LINKS.open()]
    held = test_sites(rows)
    tr, te = sides(rows, held)
    test_pages = {rows[i]["dst"] for i in te}
    print(f"{len(rows):,} links; test sites ({TEST_SITES}): {len(held):,} sites, {len(te):,} links to "
          f"{len(test_pages):,} pages, kept for step 6; {len(rows) - len(tr) - len(te):,} links between test and training sites, unused")
    rows = [rows[i] for i in tr]
    if any(host(r["src"]) in held or host(r["dst"]) in held for r in rows):
        sys.exit("stopped: a training link touches a test site")
    y = np.array([r["dst_p"] for r in rows], np.float32)
    print(f"training: {len(rows):,} links to {len({r['dst'] for r in rows}):,} pages on "
          f"{len({host(r['dst']) for r in rows}):,} sites")
    F = features(rows)
    result, base = check(rows, F, y)
    print(f"check, 5 folds of whole training sites, each target page counted once ({base:.1%} of them good):")
    for src, name in ((True, "with the linking page's score"), (False, "without it")):
        print(f"  {name:<30} AUC {result[src][0]:.3f}, good among its top {TOP:.0%} of links: {result[src][1]:.1%}")
    wt = weights(rows)
    w, b = fit(F, y, wt)
    w0, b0 = fit(without_src(F), y, wt)
    np.savez(GUESSER, w=w.astype(np.float32), b=b, w_nosrc=w0.astype(np.float32), b_nosrc=b0,
             buckets=BUCKETS, max_depth=MAX_DEPTH, hash="fnv1a-64")
    print(f"saved {GUESSER}")


def test():
    """The locked test, once: both saved versions on the links between test sites."""
    if RESULT.exists():
        sys.exit(f"the locked test has been run already (it runs once). Its result, {RESULT}:\n{RESULT.read_text()}")
    if not GUESSER.exists() or not TEST_SITES.exists():
        sys.exit(f"no {GUESSER} or {TEST_SITES}: run `train` first")
    z = np.load(GUESSER)
    if (int(z["buckets"]), int(z["max_depth"]), str(z["hash"])) != (BUCKETS, MAX_DEPTH, "fnv1a-64"):
        sys.exit(f"{GUESSER} was made with other feature settings: run `train` again")
    rows = [json.loads(line) for line in LINKS.open()]
    held = set(TEST_SITES.read_text().split())
    rows = [rows[i] for i in sides(rows, held)[1]]
    if not rows:
        sys.exit(f"no link in {LINKS} has both pages on a test site")
    F, wt = features(rows), weights(rows)
    good = np.array([r["dst_p"] >= 0.5 for r in rows])
    result = {"date": str(date.today()), "links": len(rows), "pages": len({r["dst"] for r in rows}),
              "sites": len({host(r["dst"]) for r in rows}), "good": round(float((wt * good).sum() / wt.sum()), 3)}
    for name, model, f in (("with_src", (z["w"], float(z["b"])), F), ("without_src", (z["w_nosrc"], float(z["b_nosrc"])), without_src(F))):
        p = predict(model, f, len(rows))
        result[name] = {"auc": round(auc(good, p, wt), 3), "top": round(top_share(good, p, wt), 3)}
    RESULT.write_text(json.dumps(result, indent=1) + "\n")
    print(f"locked test, {result['links']:,} links to {result['pages']:,} pages on {result['sites']:,} sites, "
          f"each page counted once ({result['good']:.1%} of them good):")
    for name, label in (("with_src", "with the linking page's score"), ("without_src", "without it")):
        print(f"  {label:<30} AUC {result[name]['auc']:.3f}, good among its top {TOP:.0%} of links: {result[name]['top']:.1%}")
    print(f"saved {RESULT}; this test will not run again")


def url_text(url):
    """The URL's words, host then path then query, as one text for an encoder."""
    u = urlsplit(url)
    return " ".join(words(u.hostname or "") + words(u.path) + words(u.query))


def potion(texts):
    """potion-base-8M: the average of each text's word-piece vectors (unknown pieces left out; none at
    all gives zeros), scaled to length 1, as model2vec does."""
    from huggingface_hub import hf_hub_download
    from safetensors.numpy import load_file
    from tokenizers import Tokenizer
    repo, rev = POTION
    tok = Tokenizer.from_file(hf_hub_download(repo, "tokenizer.json", revision=rev))
    tok.no_padding()
    tok.no_truncation()
    table = load_file(hf_hub_download(repo, "model.safetensors", revision=rev))["embeddings"]
    unk = tok.token_to_id("[UNK]")
    out = np.zeros((len(texts), table.shape[1]), np.float32)
    for i, enc in enumerate(tok.encode_batch(texts, add_special_tokens=False)):
        ids = [t for t in enc.ids if t != unk]
        if ids:
            v = table[ids].mean(0)
            out[i] = v / max(np.linalg.norm(v), 1e-12)
    return out


def minilm(texts, batch=512):
    """all-MiniLM-L6-v2: its last layer averaged over the real tokens (at most 256), scaled to length 1."""
    from transformers import AutoModel, AutoTokenizer
    repo, rev = MINILM
    tok = AutoTokenizer.from_pretrained(repo, revision=rev)
    dev = "cuda" if torch.cuda.is_available() else "cpu"
    model = AutoModel.from_pretrained(repo, revision=rev).to(dev).eval()
    out = np.zeros((len(texts), model.config.hidden_size), np.float32)
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
    with torch.inference_mode():
        for at in range(0, len(order), batch):
            ids = order[at:at + batch]
            x = tok([texts[i] for i in ids], padding=True, truncation=True, max_length=256, return_tensors="pt").to(dev)
            m = x["attention_mask"][..., None].float()
            v = (model(**x).last_hidden_state * m).sum(1) / m.sum(1)
            out[ids] = torch.nn.functional.normalize(v, dim=-1).cpu().numpy()
    return out


def link_vectors(rows, encode):
    """[link text vector, URL words vector] for each row; each distinct text is encoded once."""
    texts = sorted({r["anchor"] for r in rows} | {url_text(r["dst"]) for r in rows})
    at = {t: i for i, t in enumerate(texts)}
    V = encode(texts)
    return np.hstack([V[[at[r["anchor"]] for r in rows]], V[[at[url_text(r["dst"])] for r in rows]]])


def fit_net(F, E, y, wt):
    """Logistic regression on the words F (or None) plus a one-hidden-layer network on the vectors E
    (or None), trained together like `fit`. Returns a function giving the chance of good for (F, E)."""
    torch.manual_seed(0)
    dev = "cuda" if torch.cuda.is_available() else "cpu"
    b = torch.zeros((), device=dev, requires_grad=True)
    w = torch.zeros(BUCKETS + 2, device=dev, requires_grad=True)
    net = torch.nn.Sequential(torch.nn.Linear(E.shape[1] if E is not None else 1, HIDDEN), torch.nn.ReLU(),
                              torch.nn.Linear(HIDDEN, 1)).to(dev)

    def prep(F, E):
        """The inputs on the device, once: (number of rows, words or None, vectors or None)."""
        n = len(E) if E is not None else int(F[2][-1]) + 1   # rows are numbered in order, each with features
        if F is not None:
            idx, val, row = F
            off = np.r_[0, np.cumsum(np.bincount(row, minlength=n))[:-1]]
            F = tuple(torch.as_tensor(a, device=dev) for a in (idx, val, off))
        return n, F, None if E is None else torch.as_tensor(E, device=dev)

    def score(x):
        n, F, E = x
        s = b.expand(n)
        if F is not None:
            s = s + torch.nn.functional.embedding_bag(F[0], w[:, None], F[2], mode="sum", per_sample_weights=F[1])[:, 0]
        if E is not None:
            s = s + net(E)[:, 0]
        return s

    Y = torch.as_tensor(y, dtype=torch.float32, device=dev)
    W = torch.as_tensor(wt / wt.sum(), dtype=torch.float32, device=dev)
    opt = torch.optim.Adam([{"params": [w, b], "lr": RATE}, {"params": net.parameters(), "lr": NET_RATE}])
    x = prep(F, E)
    for _ in range(STEPS):
        opt.zero_grad()
        loss = (W * torch.nn.functional.binary_cross_entropy_with_logits(score(x), Y, reduction="none")).sum()
        penalty = L2 * (w * w).sum() + NET_L2 * sum((p * p).sum() for n, p in net.named_parameters() if n.endswith("weight"))
        (loss + penalty).backward()
        opt.step()

    def predict(F, E):
        with torch.no_grad():
            return torch.sigmoid(score(prep(F, E))).cpu().numpy()
    return predict


def compare(seeds=(0, 1, 2)):
    if not TEST_SITES.exists():
        sys.exit(f"no {TEST_SITES}: run `train` first")
    rows = [json.loads(line) for line in LINKS.open()]
    held = set(TEST_SITES.read_text().split())
    rows = [rows[i] for i in sides(rows, held)[0]]
    if any(host(r["src"]) in held or host(r["dst"]) in held for r in rows):
        sys.exit("stopped: a training link touches a test site")
    y = np.array([r["dst_p"] for r in rows], np.float32)
    F = without_src(features(rows))
    print(f"{len(rows):,} training links; encoding their texts ...")
    vectors = {"potion": link_vectors(rows, potion), "MiniLM": link_vectors(rows, minilm)}
    setups = [("words (the current guesser)", True, None), ("potion alone", False, "potion"),
              ("words + potion", True, "potion"), ("MiniLM alone", False, "MiniLM"), ("words + MiniLM", True, "MiniLM")]
    results = {name: [] for name, _, _ in setups}
    for seed in seeds:
        hosts = sorted({host(r["dst"]) for r in rows})
        random.Random(seed).shuffle(hosts)
        fold = {h: k % 5 for k, h in enumerate(hosts)}
        scored, pred = [], {name: [] for name in results}
        for k in range(5):
            tr, te = (np.array(a) for a in sides(rows, {h for h, f in fold.items() if f == k}))
            Ftr, Fte, wt = take(F, tr), take(F, te), weights([rows[i] for i in tr])
            for name, use_words, enc in setups:
                E = vectors[enc] if enc else None
                model = fit_net(Ftr if use_words else None, E[tr] if enc else None, y[tr], wt)
                pred[name].append(model(Fte if use_words else None, E[te] if enc else None))
            scored.append(te)
        te = np.concatenate(scored)
        wt, good = weights([rows[i] for i in te]), y[te] >= 0.5
        for name, p in pred.items():
            results[name].append((auc(good, np.concatenate(p), wt), top_share(good, np.concatenate(p), wt)))
        print(f"  split {seed + 1} of {len(seeds)} done", flush=True)
    print(f"5 folds of whole training sites, without the linking page's score, {len(seeds)} splits (mean, lowest-highest):")
    for name, r in results.items():
        a, t = np.array(r).T
        print(f"  {name:<28} AUC {a.mean():.3f} ({a.min():.3f}-{a.max():.3f}), "
              f"good among its top {TOP:.0%}: {t.mean():.1%} ({t.min():.1%}-{t.max():.1%})")


if __name__ == "__main__":
    commands = {"train": train, "test": test, "compare": compare}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    commands[sys.argv[1]]()
