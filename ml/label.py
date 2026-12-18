"""Batches of saved pages for Claude to rate by ml/rubric.md, in the user's style.

    .venv/bin/python ml/label.py status
    .venv/bin/python ml/label.py show dev 0             # batch 0 of the blind check
    .venv/bin/python ml/label.py save dev 0 "1 0 2 3"   # its ratings, in the order shown

Sets, each in a fixed order:
  dev  the user's dev pages minus those Claude has seen discussed or rated (data/discussed.txt): the
       blind check, compared with ml/compare.py afterwards
  new  NEW unrated pages for training: a third from each score band of ml/rate.py, at most MAX_PER_HOST
       a site, none from a locked-test site
It never prints a score or the user's rating. Answers go to data/claude_ratings.jsonl as
{url, set, rating}; a later answer replaces an earlier one.
"""
import json
import random
import sys
from pathlib import Path

from compare import user_split

OUT, SEEN = Path("data/claude_ratings.jsonl"), Path("data/discussed.txt")
BATCH, NEW, MAX_PER_HOST = 25, 1000, 3
BANDS = [(-9, 1.25), (1.25, 2), (2, 9)]   # as in ml/rate.py
HEAD, MIDDLE = 2000, 1000                 # characters shown: the start, and a piece of the middle


def sets():
    """{'dev': [page], 'new': [page]} in their fixed orders."""
    user, dev, _, test_hosts = user_split()
    seen = set(SEEN.read_text().split())
    pages = [p for p in map(json.loads, Path("data/pages.jsonl").open()) if p["score"] is not None]
    pages.sort(key=lambda p: p["url"])
    dev_pages = [p for p in pages if p["url"] in dev and p["url"] not in seen]
    random.Random(1).shuffle(dev_pages)
    rng, hosts, new = random.Random(2027), {}, []
    for low, high in BANDS:
        rows = [p for p in pages if low <= p["score"] < high and p["url"] not in user and p["host"] not in test_hosts]
        rng.shuffle(rows)
        want = len(new) + NEW // len(BANDS) + (low == BANDS[-1][0]) * (NEW % len(BANDS))
        for p in rows:
            if len(new) < want and hosts.get(p["host"], 0) < MAX_PER_HOST:
                hosts[p["host"]] = hosts.get(p["host"], 0) + 1
                new.append(p)
    rng.shuffle(new)
    return {"dev": dev_pages, "new": new}


def excerpt(text):
    text = " ".join(text.split())
    if len(text) <= HEAD + MIDDLE:
        return text
    mid = len(text) // 2
    return f"{text[:HEAD]} … [middle] … {text[mid:mid + MIDDLE]} …"


def batch(pages, n):
    return pages[n * BATCH:(n + 1) * BATCH]


def main():
    cmd, args = sys.argv[1], sys.argv[2:]
    all_sets = sets()
    done = {r["url"] for r in map(json.loads, OUT.open())} if OUT.exists() else set()
    if cmd == "status":
        for name, pages in all_sets.items():
            left = [n for n in range((len(pages) + BATCH - 1) // BATCH) if any(p["url"] not in done for p in batch(pages, n))]
            print(f"{name}: {sum(p['url'] in done for p in pages)} of {len(pages)} rated, "
                  f"batches left: {left[:5]}{' …' if len(left) > 5 else ''}")
    elif cmd == "show":
        for k, p in enumerate(batch(all_sets[args[0]], int(args[1]))):
            print(f"\n[{k}] {p['title'] or '(no title)'}\n{p['url']} · {p['words']:,} words\n{excerpt(p['text'])}")
    elif cmd == "save":
        pages = batch(all_sets[args[0]], int(args[1]))
        ratings = [int(c) for c in args[2] if not c.isspace()]
        if len(ratings) != len(pages) or any(r not in (0, 1, 2, 3) for r in ratings):
            sys.exit(f"need {len(pages)} ratings of 0-3, got {args[2]!r}")
        with OUT.open("a") as f:
            for p, r in zip(pages, ratings):
                f.write(json.dumps({"url": p["url"], "set": args[0], "rating": r}) + "\n")
        print(f"saved {len(pages)} ratings for {args[0]} batch {args[1]}")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
