"""The link guesser: the chance that a link leads to a good page, from what the crawler sees before
downloading it.

    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py train   # learn from data/links.jsonl (training sites only), save data/guesser.npz
    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py train LINKS...   # the same from several link tables (ml/links.py)
    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py test    # the locked test on the test sites: runs once, then shows the saved result
    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py compare   # the words alone vs adding a text encoder, on training sites
    HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py export    # write the saved model for the crawler to ~/mccrawl-data/guesser

What it sees, per link (a row of data/links.jsonl, made by ml/links.py):
- the words of the link text ("a:", or "a:" alone if it has none), and of the target URL's site name
  ("h:"), path ("p:") and query ("q:");
- the target's file ending ("x:"), its path depth ("d:", 6 and more count as 6), whether it stays on
  the linking page's site ("s:same" / "s:other"), nofollow ("nofollow");
- the linking page's score from the judge (src_p), or a "no score" marker if that page was skipped.
A word is a run of ASCII letters and digits, lowercased. Each "kind:word" goes to one of BUCKETS slots,
FNV-1a (64-bit, of its UTF-8 bytes) modulo BUCKETS: no word list, so the crawler can do the same in Rust.

The model (chosen 2026-12-21 with `compare`): a logistic regression on the words, plus a network with one
hidden layer on potion-base-8M vectors of the link text and of the URL's words (see `compare`), trained
together with binary cross-entropy against the judge's p of the target page (0 for a skipped page),
without the linking page's score, so the crawler needs no judge. Each target page counts once in all:
its links share a weight of 1, so the menus repeated on every page of a big site don't swamp the rest.
Good means p >= 0.5.

Test sites, kept for step 6: whole sites (hosts) sorted, shuffled with random.Random(2028) and taken in
turn until they hold 20% of the target pages. They are written once to data/guesser_test_sites.txt and
read from there afterwards, so a rebuilt link table can't move them. A link is a test link if both its
pages are on test sites, a training link if neither is; links between the two are not used. Training
stops if a training link touches a test site. `test` scores the test links once, writes
data/guesser_test.json, and refuses to run again. It was run on 2026-12-21 on the earlier model (the words
alone, with and without the linking page's score), so the chosen model has no locked test of its own:
its evidence is the check below and the live crawls.

`export` writes what the crawler (src/guesser.rs) reads: model.bin (the weights and potion's vectors, laid out
as that file says), potion's tokenizer.json, and parity.jsonl: 2,000 training links with this file's score, which
`cargo test --release --test guesser -- --ignored` compares with the crawler's.

`compare` (an experiment, training sites only): does a pre-trained text encoder add to the words? Each
link's text and its URL's words ("blog example com posts why fsync") become vectors, from potion-base-8M
(static: the average of its word pieces' vectors) or all-MiniLM-L6-v2 (a 6-layer transformer, averaged
over its tokens), each as its authors use it, scaled to length 1. A network with one hidden layer reads
them, alone or added to the words' logistic regression, all without the linking page's score (the
version for the crawler). Scored like `train`'s check, for 3 different splits of the sites into folds.
"""
import json
import os
import random
import re
import shutil
import struct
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


def check(rows, F, E, y, seed=0):
    """5 folds of whole training sites, each fold's links scored by a model trained without its sites:
    (AUC, share good among the top TOP, share of good target pages). F (words) or E (vectors) may be None."""
    hosts = sorted({host(r["dst"]) for r in rows})
    random.Random(seed).shuffle(hosts)
    fold = {h: k % 5 for k, h in enumerate(hosts)}
    scored, pred = [], []
    for k in range(5):
        tr, te = (np.array(a) for a in sides(rows, {h for h, f in fold.items() if f == k}))
        part = lambda ix: (None if F is None else take(F, ix), None if E is None else E[ix])
        pred.append(score(fit_net(*part(tr), y[tr], weights([rows[i] for i in tr])), *part(te)))
        scored.append(te)
    te, p = np.concatenate(scored), np.concatenate(pred)
    wt, good = weights([rows[i] for i in te]), y[te] >= 0.5
    return auc(good, p, wt), top_share(good, p, wt), float((wt * good).sum() / wt.sum())


def inputs(rows):
    """The chosen model's inputs: the words without the linking page's score, and the potion vectors."""
    return without_src(features(rows)), link_vectors(rows, potion)


def same_settings(m):
    return (int(m["buckets"]), int(m["max_depth"]), str(m["hash"]), str(m["encoder"]), str(m["revision"]), int(m["hidden"])) \
        == (BUCKETS, MAX_DEPTH, "fnv1a-64", *POTION, HIDDEN)


def train(*tables):
    """Learns from the link tables (data/links.jsonl if none) and saves data/guesser.npz. A page in two
    tables, from two crawls, still counts once in all (`weights`)."""
    rows = [json.loads(line) for table in tables or (LINKS,) for line in Path(table).open()]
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
    F, E = inputs(rows)
    a, top, base = check(rows, F, E, y)
    print(f"check, 5 folds of whole training sites, each target page counted once ({base:.1%} of them good):")
    print(f"  words + potion: AUC {a:.3f}, good among its top {TOP:.0%} of links: {top:.1%} (about 0.82 and 76-77% on data/links.jsonl alone)")
    m = fit_net(F, E, y, weights(rows))
    np.savez(GUESSER, **{k: np.asarray(v, np.float32) for k, v in m.items()}, buckets=BUCKETS, max_depth=MAX_DEPTH,
             hash="fnv1a-64", encoder=POTION[0], revision=POTION[1], hidden=HIDDEN)
    print(f"saved {GUESSER}")


def test():
    """The locked test, once: the saved model on the links between test sites."""
    if RESULT.exists():
        sys.exit(f"the locked test has been run already (it runs once). Its result, {RESULT}:\n{RESULT.read_text()}")
    if not GUESSER.exists() or not TEST_SITES.exists():
        sys.exit(f"no {GUESSER} or {TEST_SITES}: run `train` first")
    m = dict(np.load(GUESSER))
    if not same_settings(m):
        sys.exit(f"{GUESSER} was made with other settings: run `train` again")
    rows = [json.loads(line) for line in LINKS.open()]
    held = set(TEST_SITES.read_text().split())
    rows = [rows[i] for i in sides(rows, held)[1]]
    if not rows:
        sys.exit(f"no link in {LINKS} has both pages on a test site")
    wt, good = weights(rows), np.array([r["dst_p"] >= 0.5 for r in rows])
    p = score(m, *inputs(rows))
    result = {"date": str(date.today()), "links": len(rows), "pages": len({r["dst"] for r in rows}),
              "sites": len({host(r["dst"]) for r in rows}), "good": round(float((wt * good).sum() / wt.sum()), 3),
              "auc": round(auc(good, p, wt), 3), "top": round(top_share(good, p, wt), 3)}
    RESULT.write_text(json.dumps(result, indent=1) + "\n")
    print(f"locked test, {result['links']:,} links to {result['pages']:,} pages on {result['sites']:,} sites, "
          f"each page counted once ({result['good']:.1%} of them good):")
    print(f"  AUC {result['auc']:.3f}, good among its top {TOP:.0%} of links: {result['top']:.1%}")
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
    (or None), trained together: full-batch Adam on the weighted cross-entropy, L2 on the weights but not
    the biases. Returns the weights as numpy: w, b, and with vectors W1, b1, W2, b2."""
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

    def forward(x):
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
        loss = (W * torch.nn.functional.binary_cross_entropy_with_logits(forward(x), Y, reduction="none")).sum()
        penalty = L2 * (w * w).sum() + NET_L2 * sum((p * p).sum() for n, p in net.named_parameters() if n.endswith("weight"))
        (loss + penalty).backward()
        opt.step()

    m = {"w": w.detach().cpu().numpy(), "b": b.item()}
    if E is not None:
        m.update(W1=net[0].weight.detach().cpu().numpy(), b1=net[0].bias.detach().cpu().numpy(),
                 W2=net[2].weight.detach().cpu().numpy()[0], b2=net[2].bias.item())
    return m


def score(m, F, E):
    """The chance of a good target page for each row, from fit_net's weights, in numpy as the crawler
    will compute it: b + the words' weights + W2 . relu(W1 E + b1) + b2."""
    n = len(E) if E is not None else int(F[2][-1]) + 1
    s = np.full(n, float(m["b"]))
    if F is not None:
        idx, val, row = F
        s += np.bincount(row, weights=m["w"][idx] * val, minlength=n)
    if E is not None:
        s += np.maximum(E @ m["W1"].T + m["b1"], 0) @ m["W2"] + float(m["b2"])
    return 1 / (1 + np.exp(-s))


def export(m=None, out=Path.home() / "mccrawl-data" / "guesser", parity=2000):
    """The saved model (or `m`) for the crawler, in `out`: model.bin, tokenizer.json, parity.jsonl."""
    from huggingface_hub import hf_hub_download
    from safetensors.numpy import load_file
    from tokenizers import Tokenizer
    if m is None:
        if not GUESSER.exists():
            sys.exit(f"no {GUESSER}: run `train` first")
        m = dict(np.load(GUESSER))
        if "W1" not in m or not same_settings(m):   # the earlier words-only files have no W1
            sys.exit(f"{GUESSER} was made with other settings: run `train` again")
    repo, rev = POTION
    tokenizer = hf_hub_download(repo, "tokenizer.json", revision=rev)
    table = load_file(hf_hub_download(repo, "model.safetensors", revision=rev))["embeddings"]
    W1 = np.asarray(m["W1"], "<f4")
    hidden, width = W1.shape
    if (width, len(m["w"])) != (2 * table.shape[1], BUCKETS + 2) or len(table) != Tokenizer.from_file(tokenizer).get_vocab_size():
        sys.exit("the model, potion's vectors and its tokenizer don't fit together")
    rows = [json.loads(line) for line in LINKS.open()]
    rows = [rows[i] for i in sides(rows, set(TEST_SITES.read_text().split()))[0]]
    rows = [rows[i] for i in sorted(random.Random(0).sample(range(len(rows)), min(parity, len(rows))))]
    ps = score(m, *inputs(rows))   # before anything is written
    out.mkdir(parents=True, exist_ok=True)
    head = b"MCGUESS1" + struct.pack("<5I2f", BUCKETS, MAX_DEPTH, table.shape[1], len(table), hidden, float(m["b"]), float(m["b2"]))
    with open(out / "model.bin.part", "wb") as f:
        f.write(head)
        for a in (m["w"], W1, m["b1"], m["W2"], table):
            f.write(np.ascontiguousarray(a, "<f4").tobytes())
    os.replace(out / "model.bin.part", out / "model.bin")   # never a half-written model
    shutil.copyfile(tokenizer, out / "tokenizer.json")
    with open(out / "parity.jsonl", "w") as f:
        for r, p in zip(rows, ps):
            f.write(json.dumps({k: r[k] for k in ("src", "dst", "anchor", "nofollow")} | {"p": float(p)}) + "\n")
    size = (out / "model.bin").stat().st_size
    print(f"wrote model.bin ({size / 1e6:.0f} MB), tokenizer.json and parity.jsonl ({len(rows):,} links) to {out}")
    print("check the crawler scores them the same: cargo test --release --test guesser -- --ignored")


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
    setups = [("words alone (the earlier guesser)", True, None), ("potion alone", False, "potion"),
              ("words + potion", True, "potion"), ("MiniLM alone", False, "MiniLM"), ("words + MiniLM", True, "MiniLM")]
    print(f"5 folds of whole training sites, without the linking page's score, {len(seeds)} splits (mean, lowest-highest):")
    for name, use_words, enc in setups:
        a, t = np.array([check(rows, F if use_words else None, vectors[enc] if enc else None, y, seed)[:2] for seed in seeds]).T
        print(f"  {name:<28} AUC {a.mean():.3f} ({a.min():.3f}-{a.max():.3f}), "
              f"good among its top {TOP:.0%}: {t.mean():.1%} ({t.min():.1%}-{t.max():.1%})", flush=True)


if __name__ == "__main__":
    commands = {"train": train, "test": test, "compare": compare, "export": export}
    if len(sys.argv) < 2 or sys.argv[1] not in commands or (len(sys.argv) > 2 and sys.argv[1] != "train"):
        sys.exit(__doc__)
    if missing := [a for a in sys.argv[2:] if not Path(a).is_file()]:
        sys.exit(f"no such link table: {', '.join(missing)}")
    commands[sys.argv[1]](*sys.argv[2:])
