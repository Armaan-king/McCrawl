"""The link guesser: the chance that a link leads to a good page, from what the crawler sees before
downloading it.

    .venv/bin/python ml/guesser.py train   # learn from data/links.jsonl (training sites only), save data/guesser.npz
    .venv/bin/python ml/guesser.py test    # the locked test on the test sites: runs once, then shows the saved result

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


if __name__ == "__main__":
    commands = {"train": train, "test": test}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    commands[sys.argv[1]]()
