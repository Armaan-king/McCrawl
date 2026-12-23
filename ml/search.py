"""Searches judged crawls by meaning and by keywords.

    .venv/bin/python ml/search.py index CRAWL_DIR [CRAWL_DIR ...] [--out DIR]
    .venv/bin/python ml/search.py query "how does Raft elect a leader" [--index DIR] [-n 10] [--by both]

index reads each crawl's scored.jsonl and judged.jsonl (see ml/harvest.py for how a crawl is judged) and
writes two files to DIR (default ~/mccrawl-data/search), replacing the ones there:
- pages.db: every judged page (URL, site, title, text, the judge's p) with a keyword index of the titles and
  texts (SQLite FTS5; words are cut to their stem, so "parsers" finds "parser");
- vectors.npy: one vector per page for its meaning, from the title and the first 512 tokens. The model is
  arctic-embed-m, the encoder inside the judge (the FineWeb-Edu classifier was trained on it, frozen).
A page in several crawls, or the same text at several URLs, is kept once: the crawl given last wins.

query takes the 100 pages closest to the question in meaning and the 100 best by keywords (BM25 over the
question's words, common ones such as "how" and "the" left out, a title word counting 5 text words), and
merges them by reciprocal rank fusion: a page gets 1 / (60 + rank) from each list it is in. Pages that match
equally well come in the judge's order, the better page first; every result shows its quality (the judge's
p) and the sentence that best matches the question. Quality orders only ties: fusion keeps ranks, not how
much better a page matched, so a weight on quality would let a good page that matches poorly overtake.
"""
import argparse
import hashlib
import json
import re
import sqlite3
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np
import torch
from transformers import AutoModelForSequenceClassification, AutoTokenizer

from score import MODEL, REVISION

INDEX = Path.home() / "mccrawl-data" / "search"
ASK = "Represent this sentence for searching relevant passages: "  # arctic-embed's prefix for questions
TOKENS = 512    # read per page
POOL = 100      # candidates from each list
K = 60          # the fusion constant: rank 1 gets 1/61, rank 100 1/160
TITLE = 5.0     # a title word weighs this many text words
# Words left out of the keyword search and of picking the sentence to show: on almost every page.
COMMON = set("a an and are as at be by can do does for from has have how i in is it its not of on or that the this to "
             "was what when where which who why will with you your".split())


def pages(crawls):
    """The judged pages of these crawls, each once: a later crawl replaces an earlier one's page by URL, and
    of pages with the same text only the one from the latest crawl is kept."""
    by_url = {}
    for crawl in crawls:
        for name in ("scored.jsonl", "judged.jsonl"):
            if not (crawl / name).exists():
                sys.exit(f"no {crawl / name}: the crawl must be judged first (see ml/harvest.py)")
        p = {r["url"]: r["p"] for r in map(json.loads, (crawl / "judged.jsonl").open())}
        for r in map(json.loads, (crawl / "scored.jsonl").open()):
            if r["url"] in p:
                by_url.pop(r["url"], None)  # to the end, with the latest crawl's pages
                by_url[r["url"]] = {"url": r["url"], "host": r["host"], "title": r["title"], "text": r["text"],
                                    "p": p[r["url"]]}
    seen, kept = set(), []
    for page in reversed(by_url.values()):
        text = hashlib.blake2b(page["text"].encode(), digest_size=16).digest()
        if text not in seen:
            seen.add(text)
            kept.append(page)
    return kept[::-1]


def encoder():
    """arctic-embed-m, as the judge loads it, on the GPU if there is one."""
    tok = AutoTokenizer.from_pretrained(MODEL, revision=REVISION)
    device = "cuda" if torch.cuda.is_available() else "cpu"
    model = AutoModelForSequenceClassification.from_pretrained(MODEL, revision=REVISION).base_model.to(device).eval()
    if device == "cuda":
        model.half()
    return tok, model, device


def embed(texts, enc, batch=64):
    """One unit vector per text: the [CLS] vector of its first TOKENS tokens."""
    tok, model, device = enc
    out = np.zeros((len(texts), model.config.hidden_size), np.float16)
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))  # alike lengths share a batch: little padding
    with torch.inference_mode():
        for at in range(0, len(order), batch):
            ks = order[at:at + batch]
            x = tok([texts[k] for k in ks], truncation=True, max_length=TOKENS, padding=True, return_tensors="pt")
            v = model(**x.to(device)).last_hidden_state[:, 0].float()
            out[ks] = torch.nn.functional.normalize(v, dim=-1).cpu().numpy()
            if len(texts) > batch:
                print(f"\r  {min(at + batch, len(texts)):,} of {len(texts):,} pages", end="", flush=True)
    if len(texts) > batch:
        print()
    return out


def index(crawls, out):
    """Writes pages.db and vectors.npy to `out`, under new names first, so a failure leaves the old index."""
    found = pages(crawls)
    if not found:
        sys.exit("no judged pages in these crawls")
    out.mkdir(parents=True, exist_ok=True)
    db, vectors = out / "pages.db", out / "vectors.npy"
    new_db, new_vectors = out / "pages.db.new", out / "vectors.new.npy"
    new_db.unlink(missing_ok=True)
    con = sqlite3.connect(new_db)
    con.execute("create virtual table pages using fts5(url unindexed, host unindexed, title, text, p unindexed, "
                "tokenize = 'porter unicode61')")
    con.executemany("insert into pages (rowid, url, host, title, text, p) values (?, ?, ?, ?, ?, ?)",
                    ((i, g["url"], g["host"], g["title"], g["text"], g["p"]) for i, g in enumerate(found)))
    con.commit()
    con.close()
    print(f"{len(found):,} pages; reading them for their meaning")
    np.save(new_vectors, embed([f"{g['title']}\n{g['text']}" for g in found], encoder()))
    new_db.replace(db)
    new_vectors.replace(vectors)
    print(f"saved {db} and {vectors}")


def open_index(where):
    """(connection, vectors) of a search index, or an exit saying what is wrong."""
    db, vectors = where / "pages.db", where / "vectors.npy"
    if not db.exists() or not vectors.exists():
        sys.exit(f"no search index in {where}: make one with `ml/search.py index CRAWL_DIR...`")
    con, V = sqlite3.connect(db), np.load(vectors)
    if con.execute("select count(*) from pages").fetchone()[0] != len(V):
        sys.exit(f"the index in {where} is broken (pages and vectors don't match): make it again")
    return con, V


def by_meaning(question, V, enc):
    """Row ids of the POOL pages closest to the question in meaning, best first."""
    q = embed([ASK + question], enc)[0].astype(np.float32)
    return [int(i) for i in np.argsort(-(V.astype(np.float32) @ q), kind="stable")[:POOL]]


def by_keywords(question, con):
    """Row ids of the POOL best pages by BM25 for any of the question's words, best first."""
    words = [w for w in re.findall(r"\w+", question.lower()) if w not in COMMON]
    if not words:
        return []
    match = " OR ".join(f'"{w}"' for w in words)  # quoted: none of FTS5's own syntax gets through
    rows = con.execute(f"select rowid from pages where pages match ? order by bm25(pages, 0, 0, {TITLE}, 1, 0) "
                       f"limit {POOL}", (match,))
    return [r for (r,) in rows]


def fuse(lists, p):
    """(row id, score) by reciprocal rank fusion of ranked lists of row ids, best first; equal scores in the
    order of p (the judge's), highest first."""
    fused = defaultdict(float)
    for ranked in lists:
        for rank, i in enumerate(ranked, 1):
            fused[i] += 1 / (K + rank)
    return sorted(fused.items(), key=lambda f: (-f[1], -p[f[0]]))


def search(question, con, V, enc, n=10, by="both"):
    """The best n pages for the question: [{url, host, title, text, p, score}], best first."""
    lists = []
    if by in ("both", "meaning"):
        lists.append(by_meaning(question, V, enc))
    if by in ("both", "keywords"):
        lists.append(by_keywords(question, con))
    rows = {}
    for i in {i for ranked in lists for i in ranked}:
        url, host, title, text, p = con.execute("select url, host, title, text, p from pages where rowid = ?",
                                                (i,)).fetchone()
        rows[i] = {"url": url, "host": host, "title": title, "text": text, "p": p}
    return [rows[i] | {"score": score} for i, score in fuse(lists, {i: r["p"] for i, r in rows.items()})[:n]]


def sentence(text, question, width=240):
    """The sentence of the text with the most of the question's words (by their first five letters)."""
    stems = lambda s: {w[:5] for w in re.findall(r"\w+", s.lower()) if w not in COMMON}
    asked = stems(question)
    sentences = [s for s in re.split(r"(?<=[.!?])\s+|\n+", text) if s.strip()] or [""]
    best = max(sentences, key=lambda s: len(asked & stems(s))).strip()
    return best if len(best) <= width else best[:width - 1].rstrip() + "…"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="command", required=True)
    i = sub.add_parser("index", help="make the search index from judged crawls")
    i.add_argument("crawls", nargs="+", type=Path)
    i.add_argument("--out", type=Path, default=INDEX)
    q = sub.add_parser("query", help="search the index")
    q.add_argument("question")
    q.add_argument("--index", type=Path, default=INDEX)
    q.add_argument("-n", type=int, default=10, help="results to show (default 10)")
    q.add_argument("--by", choices=["both", "meaning", "keywords"], default="both")
    a = ap.parse_args()
    if a.command == "index":
        return index(a.crawls, a.out)
    if a.n < 1:
        sys.exit("-n must be at least 1")
    con, V = open_index(a.index)
    results = search(a.question, con, V, encoder() if a.by != "keywords" else None, a.n, a.by)
    if not results:
        print("nothing found")
    for rank, r in enumerate(results, 1):
        print(f"{rank:2}. {r['title'] or r['url']}  · quality {r['p']:.2f}")
        print(f"    {r['url']}")
        print(f"    {sentence(r['text'], a.question)}\n")


if __name__ == "__main__":
    main()
