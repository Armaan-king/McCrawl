"""The link guesser's examples: one row per link whose target page was saved, with how good it was.

    .venv/bin/python ml/links.py CRAWL_DIR [CRAWL_DIR ...] --out data/links.jsonl
    .venv/bin/python ml/links.py DIR --pages DIR/scored.jsonl --scores DIR/judged.jsonl --out data/links-NAME.jsonl

The second form is for a crawl judged on its own (ml/score.py and ml/judge.py score into its directory).

Give the crawls in the order given to ml/score.py, newest first: a page saved twice gives its links
once, from the same fetch score.py took. Row: {src, dst, anchor, nofollow, src_p, dst_p, why}.
- dst_p, the label: the judge's p (--scores, data/judge_scores.jsonl by default) of the page the link leads to, or 0 if
  that page was skipped (short, not English, a copy), a wasted download too; `why` says which.
- src_p: the judge's p of the page the link is on; None if that page was skipped.
Left out: links from a page to itself, and links to anything not in --pages (data/pages.jsonl; never
downloaded, redirects, errors, non-HTML).
"""
import argparse
import collections
import json
import sys
from pathlib import Path

PAGES = Path("data/pages.jsonl")
SCORES = Path("data/judge_scores.jsonl")


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("crawls", nargs="+", type=Path)
    args.add_argument("--out", required=True, type=Path)
    args.add_argument("--pages", default=PAGES, type=Path, help=f"ml/score.py's output (default {PAGES})")
    args.add_argument("--scores", default=SCORES, type=Path, help=f"ml/judge.py score's output (default {SCORES})")
    args = args.parse_args()
    skip = {r["url"]: r["skip"] for r in map(json.loads, args.pages.open())}
    p = {r["url"]: r["p"] for r in map(json.loads, args.scores.open())}
    if set(p) != {u for u, s in skip.items() if not s}:
        sys.exit(f"{args.scores} is not for the pages in {args.pages}: run `ml/judge.py score` again")
    counts, done = collections.Counter(), set()
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w") as out:
        for crawl in args.crawls:
            for part in sorted(crawl.glob("worker-*")) or [crawl]:
                for line in (part / "pages.jsonl").open():
                    r = json.loads(line)
                    src = r["url"]
                    if r["status"] != 200 or not r["body_hash"] or src in done:
                        continue
                    done.add(src)
                    seen = {src}
                    for link in r["links"]:
                        dst = link["url"]
                        if dst in seen:
                            counts["self" if dst == src else "again"] += 1
                            continue
                        seen.add(dst)
                        if dst not in skip:
                            counts["unsaved"] += 1
                            continue
                        why = skip[dst] or "judged"
                        counts[why] += 1
                        counts["good"] += why == "judged" and p[dst] >= 0.5
                        row = {"src": src, "dst": dst, "anchor": link["anchor"], "nofollow": link["nofollow"],
                               "src_p": p.get(src), "dst_p": p.get(dst, 0.0), "why": why}
                        out.write(json.dumps(row, ensure_ascii=False) + "\n")
    rows = sum(counts[k] for k in ("judged", "short", "language", "copy"))
    if not rows:
        sys.exit(f"no link leads to a page in {args.pages}: are these the crawls it was made from?")
    print(f"{len(done):,} pages read, {rows:,} links kept, saved {args.out}")
    print(f"  to judged pages {counts['judged']:,} ({100 * counts['good'] / rows:.1f}% of all rows good, p >= 0.5); "
          f"to skipped pages, label 0: short {counts['short']:,}, language {counts['language']:,}, copy {counts['copy']:,}")
    print(f"  left out: {counts['unsaved']:,} to pages not saved, {counts['self']:,} to the same page, "
          f"{counts['again']:,} repeats on the same page")


if __name__ == "__main__":
    main()
