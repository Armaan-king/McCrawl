"""Lets you rate saved pages by hand: the yardstick for every model that judges pages.

    .venv/bin/python ml/rate.py data/pages.jsonl data/ratings.jsonl

Shows the same 300 pages in the same order every time, a third each from the low, middle and high
scores of ml/score.py, at most MAX_PER_HOST from one site. It doesn't show the score, so it can't
sway you. Every answer is saved at once: quit whenever you like and go on later.
"""
import json
import random
import subprocess
import sys
import textwrap
from pathlib import Path

PAGES, MAX_PER_HOST = 300, 3
BANDS = [(-9, 1.25), (1.25, 2), (2, 9)]
SCALE = "0 not technical · 1 technical but thin · 2 useful · 3 excellent, in depth"


def sample(pages):
    """The pages to rate, shuffled; each carries its band of scores."""
    rng, hosts, picked = random.Random(2026), {}, []
    for band, (low, high) in enumerate(BANDS):
        rows = sorted((p for p in pages if p["score"] is not None and low <= p["score"] < high), key=lambda p: p["url"])
        rng.shuffle(rows)
        want = len(picked) + PAGES // len(BANDS)
        for p in rows:
            if len(picked) < want and hosts.get(p["host"], 0) < MAX_PER_HOST:
                hosts[p["host"]] = hosts.get(p["host"], 0) + 1
                picked.append({**p, "band": band})
    rng.shuffle(picked)
    return picked


def load(path):
    """{url: rating}; a later answer replaces an earlier one."""
    if not path.exists():
        return {}
    return {r["url"]: r["rating"] for r in map(json.loads, path.open())}


def show(page, n, total):
    print("\n" * 3 + "─" * 88)
    print(f"{n} of {total}   {page['title'] or '(no title)'}\n{page['url']}\n")
    print(textwrap.fill(" ".join(page["text"].split())[:1200], 88) + f" …\n\n{page['words']:,} words.  {SCALE}")


def main():
    source, out = map(Path, sys.argv[1:3])
    pages = sample([json.loads(line) for line in source.open()])
    ratings = load(out)
    at = next((i for i, p in enumerate(pages) if p["url"] not in ratings), len(pages))
    shown = None
    while at < len(pages):
        page = pages[at]
        if shown != at:
            show(page, at + 1, len(pages))
            shown = at
        try:
            answer = input("0-3, o = open in the browser, b = back, q = quit: ").strip().lower()
        except (EOFError, KeyboardInterrupt):
            break
        if answer in ("0", "1", "2", "3"):
            with out.open("a") as f:
                f.write(json.dumps({"url": page["url"], "band": page["band"], "rating": int(answer)}) + "\n")
            at += 1
        elif answer == "o":
            # Quiet, and in a session of its own: no browser messages here, and Ctrl-C doesn't reach it.
            subprocess.Popen(["xdg-open", page["url"]], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True)
        elif answer == "b":
            at = max(0, at - 1)
        elif answer == "q":
            break
    print(f"\n{len(load(out))} of {len(pages)} rated, saved in {out}")


if __name__ == "__main__":
    main()
