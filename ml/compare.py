"""Compares any ratings with the user's hand ratings: the yardstick for every judge.

    .venv/bin/python ml/compare.py data/claude_ratings.jsonl          # the dev pages
    .venv/bin/python ml/compare.py data/claude_ratings.jsonl --test   # the locked test: once, at the end

A ratings file has one JSON line per page, {"url", "rating"} with ratings 0-3; a later line replaces an
earlier one. Good means a rating of 2 or 3. The user's ratings are split once and for all into the dev
pages and a locked test set of whole sites (split below); nothing is tuned or looked at on the test set.
"""
import json
import random
import sys
from collections import Counter
from pathlib import Path

USER = Path("data/rastings.jsonl")   # the user's file name, typo kept
TEST_PAGES = 100


def load(path):
    """{url: rating}; a later answer replaces an earlier one."""
    return {r["url"]: r["rating"] for r in map(json.loads, Path(path).open())}


def split(hosts_by_url):
    """(dev urls, test urls): whole sites, shuffled with a fixed seed, taken until TEST_PAGES pages."""
    hosts = sorted(set(hosts_by_url.values()))
    random.Random(2026).shuffle(hosts)
    test_hosts, n = set(), 0
    for h in hosts:
        if n >= TEST_PAGES:
            break
        test_hosts.add(h)
        n += sum(v == h for v in hosts_by_url.values())
    test = {u for u, h in hosts_by_url.items() if h in test_hosts}
    return set(hosts_by_url) - test, test


def user_split(pages="data/pages.jsonl"):
    """(user ratings, dev urls, test urls, test hosts)."""
    user = load(USER)
    hosts = {}
    for line in Path(pages).open():
        p = json.loads(line)
        if p["url"] in user:
            hosts[p["url"]] = p["host"]
    dev, test = split(hosts)
    return user, dev, test, {hosts[u] for u in test}


def auc(pairs):
    """Chance that a good page (truth >= 2) gets a higher rating than a page that isn't; ties count half."""
    pos = [r for t, r in pairs if t >= 2]
    neg = [r for t, r in pairs if t < 2]
    if not pos or not neg:
        return float("nan")
    return sum((p > q) + 0.5 * (p == q) for p in pos for q in neg) / (len(pos) * len(neg))


def main():
    other = load(sys.argv[1])
    user, dev, test, _ = user_split()
    pages = test if "--test" in sys.argv else dev
    pairs = [(user[u], other[u]) for u in sorted(pages) if u in other]
    if not pairs:
        sys.exit("no rated page in common")
    n = len(pairs)
    same = sum(t == r for t, r in pairs)
    side = sum((t >= 2) == (r >= 2) for t, r in pairs)
    # Cohen's kappa on good vs not: agreement beyond what the two rates alone would give.
    pt, pr = sum(t >= 2 for t, _ in pairs) / n, sum(r >= 2 for _, r in pairs) / n
    chance = pt * pr + (1 - pt) * (1 - pr)
    kappa = (side / n - chance) / (1 - chance) if chance < 1 else float("nan")
    print(f"{'test' if '--test' in sys.argv else 'dev'}: {n} pages rated by both")
    print(f"good vs not: {side / n:.0%} agree (kappa {kappa:.2f}), exact rating {same / n:.0%}, AUC {auc(pairs):.3f}")
    grid = Counter(pairs)
    print("\n          other: 0    1    2    3")
    for t in range(4):
        print(f"  user {t}:     " + "".join(f"{grid[(t, r)]:<5}" for r in range(4)))


if __name__ == "__main__":
    main()
