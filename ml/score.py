"""Scores saved pages from 0 to 5 for how much they teach, with the FineWeb-Edu classifier.

    .venv/bin/python ml/score.py CRAWL_DIR [CRAWL_DIR ...] --out data/pages.jsonl

A CRAWL_DIR is one crawl's output, split between workers or not. Give the newest first: a page in
two crawls is taken from the first one. Writes one row per page, {url, host, title, words, lang,
skip, score, text}. A page the classifier can't judge gets no score but the reason, in `skip`:
- "copy": the same content, or nearly, as an earlier page;
- "short": under MIN_WORDS words of main text (often a page that needs JavaScript);
- "language": not English, the only language the classifier knows.
They are kept because a link to an empty page is a wasted download too.

The classifier only reads the first 512 tokens, so it gets the main text of the saved HTML, without
menus and footers (trafilatura), instead of the crawler's `text`, which often starts with them.
"""
import argparse
import collections
import json
import multiprocessing
import warnings
from pathlib import Path

# The libraries' chatter, as in search.py: urllib3's note that it can't use SOCKS proxies (none are
# used), the "Loading weights" bars, and notes the Hugging Face Hub sends. Errors still show.
warnings.filterwarnings("ignore", message="SOCKS support")
import py3langid  # noqa: E402
import torch  # noqa: E402
import trafilatura  # noqa: E402
from huggingface_hub.utils import logging as hub_logging  # noqa: E402
from transformers import AutoModelForSequenceClassification, AutoTokenizer  # noqa: E402
from transformers.utils import logging as transformers_logging  # noqa: E402
from warcio.archiveiterator import ArchiveIterator  # noqa: E402

hub_logging.set_verbosity_error()
transformers_logging.set_verbosity_error()
transformers_logging.disable_progress_bar()

MODEL = "HuggingFaceFW/fineweb-edu-classifier"
REVISION = "284663cbb2dabf9bda30d8f8cc49601251ee1631"
MIN_WORDS = 50


def saved_pages(crawls):
    """(row, HTML) of every archived page, each URL once. HTML is None for a copy."""
    urls, bodies = set(), set()
    for crawl in crawls:
        parts = sorted(crawl.glob("worker-*")) or [crawl]
        for part in parts:
            rows, rendered = {}, set()
            for line in (part / "pages.jsonl").open():
                r = json.loads(line)
                if r["status"] == 200 and r["body_hash"] and r["url"] not in urls:
                    urls.add(r["url"])
                    if r.get("rendered"):
                        rendered.add(r["url"])
                    copy = r["near_dup"] or r["body_hash"] in bodies
                    bodies.add(r["body_hash"])
                    rows[r["url"]] = {k: r[k] for k in ("url", "host", "title")}
                    if copy:
                        yield rows.pop(r["url"]), None
            for warc in sorted(part.glob("crawl-*.warc.gz")):
                with warc.open("rb") as f:
                    for rec in ArchiveIterator(f):
                        url = rec.rec_headers.get_header("WARC-Target-URI")
                        # A rendered page is read as the browser showed it: the record after its response.
                        if rec.rec_type == ("conversion" if url in rendered else "response"):
                            row = rows.pop(url, None)
                            if row:
                                yield row, rec.content_stream().read()


def extract(html):
    """The page's main text, "" if it has none."""
    try:
        return trafilatura.extract(html, include_comments=False) or ""
    except ValueError:
        # RFC 1866, on HTML, shows the code "&#12;" as text. trafilatura turns that into the character, a
        # form feed, which lxml refuses. Break such codes up; only here, so other pages read as before.
        return trafilatura.extract(html.replace(b"&amp;#", b"&amp; #"), include_comments=False) or ""


def main_text(page):
    """The page's row, with its main text and what that tells."""
    row, html = page
    text = "" if html is None else extract(html)
    words = len(text.split())
    lang = py3langid.classify(text)[0] if words >= MIN_WORDS else None
    skip = "copy" if html is None else "short" if words < MIN_WORDS else "language" if lang != "en" else None
    return {**row, "words": words, "lang": lang, "skip": skip, "score": None, "text": text}


def judge(texts, batch=128):
    """The classifier's score of each text, in the same order."""
    tokenizer = AutoTokenizer.from_pretrained(MODEL, revision=REVISION)
    device, dtype = ("cuda", torch.float16) if torch.cuda.is_available() else ("cpu", torch.float32)
    model = AutoModelForSequenceClassification.from_pretrained(MODEL, revision=REVISION, dtype=dtype).to(device).eval()
    scores = [0.0] * len(texts)
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))  # alike lengths: little padding
    for at in range(0, len(order), batch):
        ids = order[at:at + batch]
        x = tokenizer([texts[i] for i in ids], return_tensors="pt", padding=True, truncation=True, max_length=512)
        with torch.inference_mode():
            for i, s in zip(ids, model(**x.to(device)).logits.squeeze(-1).tolist()):
                scores[i] = s
    return scores


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("crawls", nargs="+", type=Path)
    args.add_argument("--out", required=True, type=Path)
    args = args.parse_args()
    with multiprocessing.Pool() as pool:
        pages = list(pool.imap(main_text, saved_pages(args.crawls), chunksize=16))
    good = [row for row in pages if not row["skip"]]
    for row, score in zip(good, judge([row["text"] for row in good])):
        row["score"] = round(score, 3)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w") as f:
        for row in pages:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
    skipped = collections.Counter(row["skip"] for row in pages if row["skip"])
    print(f"{len(pages)} pages, {len(good)} scored, skipped: {dict(skipped)}")


if __name__ == "__main__":
    main()
