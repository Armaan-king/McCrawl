"""Compares crawls by their harvest: how many of the pages they fetched are good.

    .venv/bin/python ml/harvest.py CRAWL_DIR CRAWL_DIR [...]

Each CRAWL_DIR is one finished crawl's output, split between workers or not, judged first:

    .venv/bin/python ml/score.py DIR --out DIR/scored.jsonl
    HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py score DIR/scored.jsonl DIR/judged.jsonl

Every row of pages.jsonl is one fetch out of the budget: errors, redirects, copies, short and non-English
pages count as fetches that brought nothing. A good page is one the judge gives p >= 0.5, counted once.
The crawls are cut to the length of the shortest, so they are compared at the same budget, in the order
they fetched. Next to the harvest:
- good pages a minute: a crawl that keeps to a few good sites has to wait for them;
- the sites the good pages are on, and the share on the 10 biggest: a harvest from few sites is worth less;
- the harvest on sites the guesser never trained on (data/links.jsonl, minus its test sites);
- with --render, the pages read as the browser showed them, and how many of those are good.

A render is one more fetch of the budget, so a page rendered or whose render failed counts twice. (A render
whose script moved the browser on counts once: its row doesn't say it was rendered.)

The judge also made the labels the guesser learned from, so its mistakes favour the guesser: only pages
rated by hand could show by how much.
"""
import json
import sys
from collections import Counter
from pathlib import Path

from guesser import LINKS, TEST_SITES, host

BLOCK = 1000   # fetches per line of the table


def trained_sites():
    """The sites of the guesser's training links: neither end on a test site."""
    held, sites = set(TEST_SITES.read_text().split()), set()
    for line in LINKS.open():
        r = json.loads(line)
        ends = {host(r["src"]), host(r["dst"])}
        if not ends & held:
            sites |= ends
    return sites


def read(crawl):
    """(order, settings, [(time in ms, site, good) of every fetch, in time order]) of a judged crawl."""
    for name in ("report.json", "judged.jsonl"):
        if not (crawl / name).exists():
            sys.exit(f"no {crawl / name}: the crawl must be finished and judged first (see --help)")
    good = {r["url"]: r["p"] >= 0.5 for r in map(json.loads, (crawl / "judged.jsonl").open())}
    rows = []
    for part in sorted(crawl.glob("worker-*")) or [crawl]:
        for r in map(json.loads, (part / "pages.jsonl").open()):
            url = r["url"] if r["status"] == 200 and r["body_hash"] else None
            rendered = r.get("rendered", False)
            rows.append((r["fetched_at"], r["host"], url, rendered, rendered or r.get("render_error") is not None))
    if missing := good.keys() - {url for _, _, url, _, _ in rows}:
        sys.exit(f"{crawl / 'judged.jsonl'} is not of this crawl: it has {len(missing):,} other pages")
    rows.sort(key=lambda r: r[0])
    fetches = []
    for at, site, url, rendered, browser in rows:
        # A page counts at its first fetch: pop leaves nothing for a second one.
        fetches.append((at, site, good.pop(url, False), rendered))
        if browser:
            fetches.append((at, site, False, False))  # the browser's visit
    config = json.loads((crawl / "report.json").read_text())["config"]
    order = "guesser" if config.get("guesser") else "breadth-first"
    if share := config.get("explore"):
        order += f" + {share:.0%} random"
    if config.get("render"):
        order += " + rendering"
    return order, config, fetches


def summary(fetches, trained):
    """The table's lines below the blocks, for one crawl's fetches: [(name, value)]."""
    sites = Counter(site for _, site, good, _ in fetches if good)
    n, minutes = sites.total(), (fetches[-1][0] - fetches[0][0]) / 60_000
    new = [good for _, site, good, _ in fetches if site not in trained]
    rendered = [good for _, _, good, r in fetches if r]
    top = sum(c for _, c in sites.most_common(10))
    return [
        ("all", f"{n / len(fetches):.1%}"),
        ("good pages", f"{n:,}"),
        ("good pages a minute", f"{n / minutes:,.0f}" if minutes else "-"),
        ("sites with a good page", f"{len(sites):,}"),
        ("good pages on the top 10 sites", f"{top / n:.0%}" if n else "-"),
        ("fetches on new sites", f"{len(new):,}"),
        ("good, on new sites", f"{sum(new) / len(new):.1%}" if new else "-"),
        ("pages rendered", f"{len(rendered):,}"),
        ("good pages from renders", f"{sum(rendered):,}"),
    ]


def main():
    crawls = [Path(a) for a in sys.argv[1:]]
    if not crawls or any(str(c).startswith("-") for c in crawls):
        sys.exit(__doc__)
    orders, configs, fetches = zip(*map(read, crawls))
    n = min(map(len, fetches))
    if n == 0:
        sys.exit("a crawl without a single fetch can't be compared")
    differ = [k for k in configs[0] if k not in ("guesser", "explore", "render", "parse_workers") and any(c.get(k) != configs[0][k] for c in configs)]
    if differ:
        print(f"careful, the crawls had different settings: {', '.join(differ)}")
    print(f"the first {n:,} fetches of each crawl; good = the judge's p >= 0.5")
    line = lambda name, cells: print(f"{name:<32}" + "".join(f"{c:>26}" for c in cells))
    line("", [c.resolve().name[-24:] for c in crawls])
    line("good, by fetches", orders)
    for at in range(0, n, BLOCK):
        end = min(at + BLOCK, n)
        line(f"  {at + 1:,}-{end:,}", [f"{sum(g for _, _, g, _ in f[at:end]) / (end - at):.1%}" for f in fetches])
    trained = trained_sites()
    for lines in zip(*(summary(f[:n], trained) for f in fetches)):
        line(lines[0][0], [value for _, value in lines])


if __name__ == "__main__":
    main()
