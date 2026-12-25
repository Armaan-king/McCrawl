<div align="center">
  <h1>McCrawl</h1>
  <p><strong>A fast, polite web crawler that learns which links are worth following, then answers questions from what it found.</strong></p>
  <p>Rust crawler · Learned link guesser · JavaScript rendering · Search by meaning and keywords</p>
  <p>
    <a href="#see-it-run">See it run</a> ·
    <a href="#get-started">Get started</a> ·
    <a href="#how-it-works">How it works</a> ·
    <a href="#results">Results</a> ·
    <a href="#commands">Commands</a> ·
    <a href="https://huggingface.co/Armaan-king/mccrawl-models">Models</a> ·
    <a href="https://huggingface.co/datasets/Armaan-king/mccrawl-ratings">Dataset</a>
  </p>
  <a href="assets/search.mp4"><img src="assets/search.gif" width="820" alt="mccrawl search answering why futures need to be pinned in Rust: a post on pin projections, the Rust RFC on Pin and the Async Book come first, each with its match, quality, address and best sentence"></a>
  <p><sub>A question asked of a 30,000-fetch crawl. Click for the video.</sub></p>
</div>

McCrawl starts from a list of websites, follows their links out across the web, and saves the pages it finds. Three models make it more than a downloader:
- a **link guesser** inside the crawler picks the links most likely to lead to good pages, so those are fetched first;
- a **judge** gives every saved page a chance, from 0 to 1, that it is good;
- **search** answers plain-English questions from the good pages.

The crawler is written in Rust, for speed, and runs the guesser itself. The judge and search are Python.

<p align="center"><sub>ONE LAPTOP, ONE HOME CONNECTION, 25 DECEMBER 2026</sub></p>

| 3 min 51 s | 67 in 100 | 15,553 | 22,540 |
|:---:|:---:|:---:|:---:|
| for 30,000 fetches | fetches gave a good page, against 21 in link order | sites reached from 163 starting ones | pages to search, by meaning and by keywords |

What it is built to do well:
- **Fast:** download from thousands of websites at the same time, on one laptop.
- **Polite:** never overload a website. It waits between requests to the same site, slows down when a site is slow or says "too many requests", and follows each site's `robots.txt` rules.
- **No repeats:** skip URLs it has already seen, and spot pages that are copies or near-copies of each other.
- **Standard output:** save pages as WARC files, the format web archives use.

> **Status:** all five parts are done: the core crawler, [splitting a crawl between processes](#splitting-a-crawl-between-processes) and [resuming it](#saving-and-resuming), [choosing good links first](#choosing-good-links-first), [pages that need JavaScript](#pages-that-need-javascript), and [searching a crawl](#searching-a-crawl). 292 tests. The trained models are [on Hugging Face](https://huggingface.co/Armaan-king/mccrawl-models), with [the ratings they learned from](https://huggingface.co/datasets/Armaan-king/mccrawl-ratings).

## Explore

[See it run](#see-it-run) · [Get started](#get-started) · [How it works](#how-it-works) · [Results](#results) · [Commands](#commands) · [The plan](#the-plan) · [Folders](#folders) · [License](#license)

## See it run

Three commands take you from a list of sites to answers: crawl, index, search. Every picture below is from a real run on the laptop; the two animations open a video.

### 1. Crawl

```sh
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --render --out ~/mccrawl-data/final
```

Give it a file of starting sites and a budget of fetches. While it runs, the dashboard shows:
- **pages** fetched and how fast, and how quickly sites answer (p50 is the median, p99 the slowest 1%);
- **slots:** the downloads running at once;
- **hosts:** the sites found, and the URLs waiting;
- **answers by kind:** 2xx is a page, 3xx a redirect, 4xx a refusal or a missing page, 5xx a server error.

Ctrl-C stops it gracefully, and `--resume` carries it on.

<img src="assets/crawl.jpg" width="720" alt="The live crawl dashboard: 20,393 of 30,000 pages, 155 pages a second, 13,057 hosts and 293,851 URLs queued, with bars for the answers by status">

*A real crawl of the 163 sites in [`seeds/technical.txt`](seeds/technical.txt), 2 min 39 s in: 20,393 of 30,000 fetches, 155 pages a second, 13,057 sites found and 293,851 URLs waiting.*

[![The dashboard live during mccrawl bench, against the fake web built into McCrawl](assets/bench.gif)](assets/bench.mp4)

*Watch the same dashboard live, in `mccrawl bench`. That's McCrawl's built-in fake web: 10,000 sites on this machine, under the real politeness rules (1 second between requests to a site). With 1,024 slots it fetches about 5,000 pages a second.*

### 2. Judge and index

```sh
mccrawl index ~/mccrawl-data/final
```

The crawl ends by printing this command. `index` first judges every page:
- it pulls out each page's main text;
- it leaves out copies, very short pages and pages not in English;
- the judge gives each of the rest its chance of being good.

Then it reads the pages for their meaning and their words, into `~/mccrawl-data/search`.

<img src="assets/desktop.jpg" alt="The whole screen: on the left the crawl finishing, 29,756 pages in 3 minutes 51, then mccrawl index judging 22,611 pages, 89% good, and indexing 22,540; on the right mccrawl --help">

*The whole screen, on CachyOS with niri, Noctalia and kitty. On the left, the end of the crawl above, then its index: 24,319 pages read, 22,611 judged (89% good) and 22,540 indexed. On the right, `mccrawl --help`. The index took 28 minutes on the laptop's GPU: 9 to pull out the text, 17 to judge and 2 to index. The judge reads up to 2,040 tokens of every page; the index reads 512.*

### 3. Search

```sh
mccrawl search "how does the borrow checker prevent data races"
```

<img src="assets/search-borrow.jpg" width="720" alt="Search results for how does the borrow checker prevent data races: posts from Niko Matsakis's blog, the Rust blog and the Rust compiler guide, each with match and quality">

Each result shows:
- its rank and title;
- **match:** how sure the reranker is that the page answers (green from 0.7, yellow from 0.3, red below);
- **quality:** the judge's chance that the page is good;
- the page's address and the sentence that matches best.

`--fast` skips the reranker, which is much faster. `--by keywords` is best for exact names such as `EADDRINUSE`. The first search downloads the reranker, which is 1.2 GB.

### 4. Compare crawls

```sh
mccrawl compare ~/mccrawl-data/step8/known-guesser ~/mccrawl-data/final
```

`compare` judges the crawls if they need it, then puts them side by side at the same number of fetches. It gives good pages per 100 fetches for every block of 1,000, then the totals. Here, the crawl above against the first guesser's crawl of the same 163 sites, three days earlier:

| | First guesser, 22 Dec | Retrained guesser and `--render`, 25 Dec |
|---|---:|---:|
| Good pages per 100 fetches | 58.2 | **67.2** |
| Good pages | 17,450 | **20,141** |
| Sites with a good page | 1,584 | 1,738 |
| Good pages from rendered pages | 0 | 65 |
| Time | 8 min 50 s | 3 min 51 s |

- **These are sites the retrained guesser knows.** It learned partly from the 22 December crawl. On sites it had never seen, it gets 63.8 ([below](#choosing-good-links-first)).
- **The time is mostly the sites, not the crawler.** On the 25th they answered in 0.47 s (median) against 1.13 s, and the 22nd had two network outages.

<details>
<summary><strong>About the pictures</strong></summary>

The two animations were recorded from real runs with [`assets/record.py`](assets/record.py). It runs a command in a pseudo-terminal, keeps every screen it draws, and turns them into a video and a GIF in McCrawl's own colors. Pauses longer than 1–2 seconds are shortened, so the search looks quicker than the 6 seconds it took, models loading included.
- The search ran on the index above.
- The bench ran on the fake web, so no real site saw it.

The still pictures are screenshots of a terminal during the 25 December run.

</details>

## Get started

### Set up once

You need Git, Rust (`cargo`) and Python 3. Chromium is only needed for `--render`. An NVIDIA GPU makes judging and searching much faster; without one they run on the CPU.

```sh
# The code, and the crawler
git clone https://github.com/Armaan-king/McCrawl && cd McCrawl
cargo build --release

# The Python half: the judge, the guesser's training, search
python3 -m venv .venv && .venv/bin/pip install -r ml/requirements.txt

# `mccrawl` from anywhere (the PATH line only if ~/.local/bin isn't on your PATH yet)
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/mccrawl" ~/.local/bin/mccrawl
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc

# Your page or email address: every site you crawl sees it
echo 'export MCCRAWL_CONTACT=https://example.com/about-my-crawler' >> ~/.bashrc

# Only for --render (or your system's package manager)
sudo pacman -S chromium
```

Then open a new terminal, or run `source ~/.bashrc`. The link follows every `cargo build --release`.

Last, download the trained judge and link guesser from [Hugging Face](https://huggingface.co/Armaan-king/mccrawl-models), still in the McCrawl folder:

```sh
.venv/bin/hf download Armaan-king/mccrawl-models judge.npz --local-dir data
.venv/bin/hf download Armaan-king/mccrawl-models --include "guesser/*" --local-dir ~/mccrawl-data
```

The judge goes into `data/` and the guesser into `~/mccrawl-data/guesser`, where McCrawl looks for them.

The pages they learned from are a dataset, [mccrawl-ratings](https://huggingface.co/datasets/Armaan-king/mccrawl-ratings): 888 pages rated from 0 to 3 by a person and by Claude, given by address.

### Crawl, then search

```sh
mccrawl crawl --seeds seeds/technical.txt --budget 30000
mccrawl index ~/mccrawl-data/run-<id>      # the folder the crawl prints at the end
mccrawl search "how does Raft elect a leader"
```

`index` judges the crawl first if it hasn't been judged yet, so these three are all it takes. Every other command and option is in [Commands](#commands).

## How it works

### From starting sites to answers

```mermaid
flowchart LR
    S(["Starting sites"]) --> C["Crawler<br/>fetches politely;<br/>the guesser picks<br/>the next link"]
    C -- "a page empty until<br/>its JavaScript runs" --> R["Headless<br/>Chromium"]
    R -- "what it showed" --> C
    C --> A[("Web archive<br/>pages.jsonl")]
    A --> J["Judge<br/>each page's chance<br/>of being good"]
    J --> I[("Search index<br/>words + meaning")]
    I --> Q["Search<br/>two lists mixed,<br/>copies left out,<br/>reranked"]
    J -.->|taught| G["Link guesser"]
    G -.->|runs inside| C
```

| Part | What it does | Made with |
|---|---|---|
| **Crawler** | Fetches from thousands of sites at once, one download at a time per site, `robots.txt` obeyed | Rust: `tokio`, `reqwest`, `lol_html` |
| **Link guesser** | Scores every link from its words and its URL before it is fetched; the likeliest go first | A small network on [potion-base-8M](https://huggingface.co/minishlab/potion-base-8M) word vectors (MIT), about 0.1 ms a link, inside the crawler |
| **Renderer** | Opens again the pages that stay empty until their JavaScript runs | Headless Chromium, through `chromiumoxide` |
| **Judge** | Gives every saved page its chance of being good | The encoder of the [FineWeb-Edu classifier](https://huggingface.co/HuggingFaceFW/fineweb-edu-classifier) (Apache 2.0, built on [arctic-embed-m](https://huggingface.co/Snowflake/snowflake-arctic-embed-m)), with a head trained on 700 hand-rated pages |
| **Index** | Keeps every page's words and meaning side by side | SQLite full-text search, and vectors from the judge's encoder |
| **Search** | Mixes the two lists, leaves out copies, and reranks the top 30 | Reciprocal rank fusion, [Qwen3-Reranker-0.6B](https://huggingface.co/Qwen/Qwen3-Reranker-0.6B) (Apache 2.0) |

### Inside the crawler

```mermaid
flowchart LR
    seeds(["Starting URLs"]) --> F

    subgraph SCHED["Scheduler: the only part that touches the to-do list"]
        F["To-do list<br/>URLs waiting,<br/>grouped by website"]
    end

    F -- "next URL that is allowed now" --> FT["Downloaders<br/>many at once"]
    FT -- "HTML pages" --> P["Readers<br/>pull out links and text,<br/>one per CPU core"]
    P -- "title, text, links, fingerprint" --> FT
    FT -- "how it went, the page,<br/>its links" --> F
    F -- "the page" --> ST["Saver<br/>writes everything to disk"]
    ST --> OUT[("Web archive .warc.gz<br/>pages.jsonl · report.json")]
```

In words:
1. The scheduler picks the next URL that is allowed to be downloaded right now.
2. A downloader fetches it. Many downloads run at the same time.
3. HTML pages go to a reader, which pulls out the links, title and text.
4. The result goes back to the scheduler as one piece: new links join the to-do list (cleaned up, and skipped if seen before) and the page goes to disk.
5. This repeats until the page budget is used up or there is nothing left to do.

If the readers fall behind, the downloaders wait, so memory never fills up with unread pages.

### Being polite to websites

The rules for each website:
- **One at a time:** at most one download at a time from any website.
- **Wait between downloads.** The wait is the longest of these three:
  - 1 second;
  - 5 × how long the site took to answer (a slow answer usually means a busy server);
  - the delay the site asks for in its `robots.txt`.
- **Back off when told to:**
  - "Too many requests" (HTTP 429) or "busy" (503) doubles the wait, up to 10 minutes.
  - Each successful download halves it again.
  - If the site says exactly how long to wait (`Retry-After`), wait that long.
- **Read `robots.txt` first,** and never download pages it forbids.
  - If `robots.txt` fails to load because the site is erroring, download nothing from that site.
  - Try `robots.txt` again after 1 minute, then after 2.
  - After 3 failures, give up on the site.
- **Know when to stop:** give up on a site after 5 failures in a row, and stop at a page limit per site.
- **Don't blame sites for your own network.** If 16 page downloads in a row get no answer at all, the problem is this machine's connection, not the sites. The crawler then:
  - starts nothing new and shows "paused" on screen;
  - gives back the downloads that were running, so they don't count against their sites, their retries or the page budget;
  - checks every 2 s, then 4, 8, 16, up to every 30 s, whether the network is back, by opening a plain connection to a few sites that answered lately (no page request, so no site sees a visit);
  - starts again as soon as a check gets through. After 12 failed checks (about 4.5 minutes) it starts again anyway, in case those sites went down rather than the network, so a crawl of dead sites still ends.

Behind the scenes, every website is always in exactly one of these states:

```mermaid
stateDiagram-v2
    [*] --> Waiting: first URL from a new site
    Waiting --> Ready: wait is over
    Ready --> Downloading: its turn, most important site first
    Downloading --> Waiting: done, start the next wait
    Downloading --> NothingToDo: done, no URLs left for this site
    NothingToDo --> Waiting: a new URL for this site shows up
    Downloading --> GivenUp: 5 failures in a row, or robots.txt failed 3 times
    GivenUp --> [*]

    note right of Ready
        A site's first download is always
        its robots.txt, read again every 24 h.
    end note
```

Internally there are two lines:
- **Waiting line:** sites sorted by "when is this site allowed again?".
- **Ready line:** sites sorted by "how important is this site's best URL?".

The first line keeps the crawler polite and the second keeps it useful. Both stay fast with millions of sites: picking the next one takes a few dozen steps, not one step per site.

### Avoiding repeats and traps

| Problem | What McCrawl does |
|---|---|
| One page, many spellings (`HTTPS://Example.com:443/x#top` and `https://example.com/x`) | Rewrites every URL into one standard form |
| Endless URLs (links that loop forever, like `/a/b/a/b/a/b/...`) | Skips URLs over 2048 characters or with a path part repeated more than 3 times, follows at most 5 redirects, and limits pages per site |
| The same URL found again | Remembers a short hash (an 8-byte code) of every URL seen |
| An exact copy of a page | Compares a hash of the page content |
| A near copy (same article, different ads) | Gives each page a text fingerprint (SimHash) so similar pages get similar fingerprints, then finds close matches with a lookup table instead of checking every page |

### Splitting a crawl between processes

`--workers 4` runs the crawl as 4 processes. Every website belongs to exactly one of them, picked by a hash of its name, so the rule "one download at a time from any website" holds across the whole crawl without the workers asking each other.

```mermaid
flowchart TB
    C["Coordinator<br/>starts the workers, adds up their numbers,<br/>decides when the crawl is over"]
    C <--> A["Worker 0<br/>its own sites, to-do list,<br/>downloaders and files"]
    C <--> B["Worker 1<br/>its own sites, to-do list,<br/>downloaders and files"]
    A -- "links to worker 1's sites" --> B
    B -- "links to worker 0's sites" --> A
```

- **Links travel to their owner.** A worker that finds a link to another worker's site sends it there over a local connection, and the owner skips it if it has seen it.
- **The settings are totals.** The page budget, the download slots and `--max-rate` are split evenly, so the limits that suit your network still hold.
- **Knowing when it's over is the tricky part.** A worker with nothing to do may get a link a moment later. The coordinator ends the crawl only after asking everyone twice in a row and hearing that all are idle, every link sent has arrived, and nothing was sent in between (Mattern's four-counter method).
- **Ctrl-C loses nothing:** links on their way between workers still arrive and are counted before the workers finish.
- **Crashes are clean:** if a worker dies, the others finish their downloads and stop, and the error names it. If the coordinator dies, the workers stop by themselves. Either way the crawl can be resumed.

Limits: all workers run on one machine; copies of a page are only spotted within one worker's sites; a worker that runs out of links doesn't take over another's share of the budget; and two sites on the same server count as two sites, so that server can get two requests at once.

### Saving and resuming

A crawl can be stopped with Ctrl-C, or crash, or lose power, and be carried on later with `mccrawl crawl --resume <its folder>`. Every page ends up in the output exactly once.

- **The to-do list is a file.** Every URL is written to `queue.jsonl` once, when it is found, and crossed off with one more line when it has been dealt with. Memory only holds where in the file each waiting URL is and how important it is: 16 bytes.
- **So a save is small.** The big files only ever grow. A save (`checkpoint.json`, every minute and on Ctrl-C) just notes how long each one is, plus the counters and how each site is doing: failures, how long to wait.
- **A save is one exact moment.** One part of the program, the scheduler, handles a finished download in a single step: the page, its links and its site's state. A save falls between two such steps, never in the middle of one.
- **After a crash,** whatever the files got after the last save is cut off, and those pages are downloaded again: at most a minute's worth. Downloads that were running go back on the list.
- **Sites don't suffer for it.** Each one first waits out what was left of its wait, and at least its usual delay, since it may have been visited right before the crash. Its `robots.txt` is read again.
- **Split crawls** save all workers at the same moment, so that a link one worker has sent is one the other has received. After a hard crash, the few links on their way at that very moment can be missing. Ctrl-C loses none.

Both files are deleted once the crawl is finished.

## Results

Measured on one laptop, never estimated: an Intel i9-14900HX (32 threads) with an RTX 4070 Laptop GPU and a home connection. The first results ran under WSL on Windows, and the later ones under native Linux, as each section says.

### Speed, on a fake web

`mccrawl bench` crawls a fake web served on the same machine: 10,000 websites, pages of about 30 KB, 200,000 pages a run.
- **Raw mode:** no waiting and instant answers, so it measures the crawler's own top speed.
- **Polite mode:** the real rules (1 second between requests to a site, longer if it asks) and answers that take 20–200 ms. One site in ten asks for a 2-second wait and one in ten has its robots.txt down (so gets nothing), so the most politeness allows is 8,500 pages a second.

| Download slots | Raw, pages/s | Polite, pages/s | Polite, share of the most allowed |
|---:|---:|---:|---:|
| 64 | 9,390 | 542 | 6.4% |
| 256 | 10,219 | 2,162 | 25.4% |
| 1,024 | 9,276 | 6,667 | 78.4% |

- **Few slots: a simple limit.** A slot handles one page at a time and an answer takes about 0.11 s, so 64 slots can't do more than 64 ÷ 0.11 ≈ 580 pages a second (Little's law). Measured: 542.
- **1,024 slots: politeness is the limit.** For 27 of the 30 seconds, a slot was free but no site was allowed yet. The rest of the gap is the rule itself: each site waits after its answer, not from when it was asked.

### Splitting between workers, on the fake web

Measured later on the same laptop, under native Linux.

**On one machine, more workers don't make it faster.** One process already keeps the whole machine busy, so 4 workers give 12,695 pages a second in raw mode against 13,029 for one process, and 79.2% of the politeness limit against 79.6%. Splitting costs almost nothing, but it only pays off when it adds hardware.

**With more hardware, it grows.** Each worker here gets 2 CPU cores of its own, like adding small machines one by one (raw mode, the median of 3 runs):

| Workers | CPU cores | Pages/s | Speed-up |
|---:|---:|---:|---:|
| 1 | 2 | 2,019 | 1× |
| 2 | 4 | 3,583 | 1.8× |
| 4 | 8 | 6,075 | 3.0× |
| 8 | 16 | 9,796 | 4.9× |

It falls short of 8× because all the cores share one chip's memory and power, not because of the links: a fake web with no links between sites, so nothing for the workers to send each other, gives the same 4.9×.

### The to-do list on disk

Memory for the to-do list alone, filled with new URLs from 10,000 sites, before and after it moved to a file:

| URLs waiting | All in memory | On disk | The file |
|---:|---:|---:|---:|
| 1,000,000 | 274 MB | 54 MB | 229 MB |
| 3,000,000 | 829 MB | 121 MB | 693 MB |
| 10,000,000 | 2,342 MB | 377 MB | 2,315 MB |

About 40 bytes a URL stay in memory: its place in the file, and its hash in the table of URLs already seen. It does still grow with the crawl. In a whole raw-mode crawl with 2.4 million URLs waiting at the end, the peak fell from about 1,000 MB to 380 MB. Top speed stayed the same within the noise: over 9 pairs of runs, old against new, the new one was 1% slower on average, and anywhere from 5% slower to 4% faster.

**Crash test:** a 300,000-page raw-mode crawl, killed with `kill -9` five times and resumed each time, as one process and again as four workers. Both ended with exactly 300,000 rows and no page saved twice, and `warcio` read every web archive cleanly.

### What profiling found

CPU profiles (`perf`) of raw mode led to two fixes:

| Build | Raw pages/s (64 / 256 / 1,024 slots) | CPU seconds a run |
|---|---|---|
| Start | 1,021 / 1,014 / 1,038 | ~325 |
| 1. Compress pages in the readers, not the saver | 8,806 / 7,966 / 7,454 | ~650 |
| 2. A faster compression library | 10,262 / 8,128 / 10,072 | ~320 |

1. **The saver was the bottleneck.** One thread compressed every page into the web archive and ran at 100% while everything else idled, so speed was stuck near 1,000 pages a second whatever the slots. Each archived page is compressed on its own, so the 32 readers now do it in parallel. That made it 7–9× faster.
2. **Compression was then 68% of all CPU time.** Switching to the `zlib-rs` library halved the CPU per page.

What's left: the saver thread is the limit again in raw mode, mostly the time spent writing about 300 MB a second of files.

### A real crawl

The 163 sites in [`seeds/technical.txt`](seeds/technical.txt), 30,000 fetches, 512 slots (the default then), robots.txt obeyed, over a home connection:

| | |
|---|---|
| Time | 5 min 4 s |
| Answers | 25,198, about 83 a second |
| Pages saved | 17,860 HTML pages, in a 596 MB web archive that `warcio` reads cleanly |
| Websites | 33,406 found, pages fetched from 7,539; 157 of the 160 seed sites reached |
| Skipped because robots.txt said no | 2,795 URLs |
| Copies found | 425 exact, 1,136 near |
| Timeouts | 4,779, 16% of fetches |
| Peak memory, CPU | 540 MB, 97 s |

What it shows:
- **The network is the limit, not the computer.** It used 97 CPU seconds in 5 minutes.
- **Following every link drifts off topic.** Only 26% of the saved pages came from the seed sites. Choosing which links to follow first is part 3's job.
- **A bug it found:** the crawler kept connections open to reuse them for a site's next page. On the real web, reused connections often hung until the timeout. Side-by-side test crawls showed 15–22% timeouts with reuse and 5–7% without, while `curl` fetched the hung pages fine from the same machine. Now every fetch opens its own connection. Compared with the first real crawl, this one took 25% less time, gave up on 938 sites instead of 3,650, and used half the memory.
- **The timeouts were the home router.** Later crawls with `ping` and DNS checks running alongside showed the whole connection dropping for 30–90 s at a time at 256 and 512 slots, with the router itself no longer answering. All three settings averaged about 65 pages a second, but 128 slots had no outages and 0.4% errors, so 128 is now the default. A server connection should handle more. Since then the crawler also pauses during a network outage instead of failing every download, and `--max-rate` can cap how many new connections it opens per second.

### A real crawl, split between 4 workers

The same 163 seeds and 30,000 fetches with 128 slots, under native Linux over a home connection. The one-process crawl ran three days earlier, with the build before part 2.

| | One process | 4 workers |
|---|---:|---:|
| Time | 7 min 40 s | 8 min 33 s |
| Pages a second, whole crawl | 65.0 | 58.1 |
| Fetches a second, first 7 minutes | 66.3 | 65.0 |
| Answers | 29,880 | 29,787 |
| Pages in the web archive | 21,135 | 21,014 |
| Websites found | 52,529 | 51,564 |
| Errors | 120 (0.4%) | 279 (0.9%) |
| Peak memory, all processes together | 600 MB | 674 MB |

What it shows:
- **The rules held.** No site was fetched by two workers, no page was saved twice, and no two page fetches from one site started less than a second apart. `warcio` reads all four web archives cleanly.
- **On one home connection, splitting isn't faster.** The slots are a total, so 4 workers share the same 128. Splitting pays off with more hardware, not more processes.
- **The slower end was the connection.** 201 of the 255 timeouts came in two bursts, about 5 and 7.5 minutes in; the second hit all four workers at once. Each worker noticed an outage and paused. The first worker also ran out of budget about 30 seconds before the last, because they don't share what's left.
- **Some copies go unnoticed.** Each worker only compares its own pages: they found 247 of the 286 exact copies.

Not measured: memory on a real crawl in one process, with the to-do list on disk.

### Choosing good links first

The link guesser scores every link before it is fetched, from its text and its URL, and the likeliest to lead to a good page go first. Without it, links go in the order they were found (breadth-first). Four real crawls of 30,000 fetches, one after another on the same home connection, native Linux: two from the 163 seeds, whose sites the guesser partly learned from, and two from 93 seeds on sites it had never seen.

| | Known seeds, breadth-first | Known seeds, guesser | New seeds, breadth-first | New seeds, guesser |
|---|---:|---:|---:|---:|
| Good pages per 100 fetches | 21.2 | **58.2** | 18.1 | **58.0** |
| Good pages | 6,368 | 17,482 | 5,443 | 17,386 |
| Good pages a minute | 522 | 2,207 | 735 | 2,264 |
| Good per 100 fetches, only sites it never trained on | 11.9 | 54.0 | 18.6 | 57.1 |
| Sites with a good page | 1,696 | 1,585 | 2,577 | 1,569 |

- **Good** means that the judge, a model trained on hand-rated pages, says so. On 100 pages it had never seen, 94% of the pages it called good were good to the person who rated them.
- **The judge also taught the guesser,** so its mistakes count in the guesser's favor. For a tie, about two thirds of the guesser's good pages would have to be misjudged.
- **The price is variety.** The guesser goes deep into fewer sites, and brings more reference pages.

**Taught again from its own crawls.** A crawl with `--explore 0.1` (one fetch in ten for a link picked at random) cost nothing measurable: 58.1 good pages per 100 fetches against 58.2. The guesser was then trained again on the old crawls plus two of its own (deep pages, and the random picks it would not have chosen). From the new seeds again, 30,000 fetches: **63.8** good pages per 100 fetches instead of 58.0 (19,136 against 17,386), on 1,762 sites instead of 1,569. That crawl ran slower, as the sites, crawled for the third time that day, answered more slowly and more often asked it to wait.

### Pages that need JavaScript

With `--render`, a page that stays empty until its script runs is opened again in headless Chromium. From the 93 new seeds, 30,000 fetches, with the link guesser, on 24 December, against the same crawl without rendering two days earlier:

| | Without rendering | With `--render` |
|---|---:|---:|
| Good pages per 100 fetches | 63.8 | 63.8 |
| Good pages | 19,116 | 19,112 |
| Sites with a good page | 1,761 | 1,754 |
| Pages rendered | 0 | 165 (3 more turned the browser away) |
| Good pages from renders | 0 | 63 |
| Bot checks met | not counted | 179 (162 of them 403s) |

- **It costs nothing you can see.** A render is one more fetch, and 165 of them didn't move the harvest. On the fake web, with rendering off, the speed is the same as before (12,931 and 12,891 pages a second, four runs each).
- **It reaches pages that were empty before.** The 63 good pages would have been empty shells: Angular's and Material's docs, Apple's developer pages, go.dev, RxJS. Of the 165, 68 were still short, copies or not English.
- **Shells are rare.** 168 of the 24,220 pages saved needed the browser (about 1 in 140), on 67 sites.
- **Bot checks are left alone.** Most were 403s, on sites such as cloudflare.com, medium.com and stackoverflow.com, which then waited longer, and were dropped after five in a row.
- The crawl took 5 minutes 17 seconds against 13 minutes 33, because the sites answered much faster that day (median 0.73 s against 2.2 s), not because of rendering.

### Searching a crawl

`ml/search.py` makes a search index from judged crawls and answers questions from it. It finds pages two ways and mixes the two lists: by **meaning** (each page becomes a vector, with the model inside the judge, so "servers agreeing on a leader" finds Raft) and by **keywords** (SQLite's full-text search, so `EADDRINUSE` finds the pages that say it). Copies (the same article on two sites) are shown once. Then a **reranker**, Qwen3-Reranker-0.6B, reads the question together with each of the first 30 pages and is asked whether the page answers it; they are put in order of how sure it is. The 24 December crawl with `--render`, 22,042 pages, took 2 minutes 15 seconds to index on the laptop's GPU.

| | Meaning | Keywords | Both | Both, reranked (the default) |
|---|---:|---:|---:|---:|
| Questions about ideas (30): relevant pages in the top 5 | 40% | 29% | 41% | **45%** |
| Exact names (6, such as `EADDRINUSE`): pages in the top 5 that contain the name | 13% | 100% | 70% | **80%** |
| Time a search, once the models are loaded | 0.05 s | 0.03 s | 0.07 s | 2 s |

- **Relevant** means a page would help someone who asked, not one that only shares a word. Claude rated each page without knowing which method found it. 10 of the 30 questions were written after a first round, to check a change, which made no difference and was taken out.
- **Mixing both is the safe choice.** Meaning alone is as good on questions about ideas, but misses exact names.
- **The reranker helps, a little, at a cost.** It gained on both kinds of question (for "memory safety bugs in C", 5 relevant pages in the top 5 instead of 2), and lost a page on a few. It only reorders pages the two lists found, so it can't find a page they missed, and it takes 2 seconds a search on the laptop's GPU. `mccrawl search --fast` skips it.
- **A crawl can't answer what it didn't fetch.** For 5 of the 30 questions, such as "what is a bloom filter" or "what is a CRDT", no method found a relevant page, and for 4 of them the crawl doesn't seem to have one.
- **The judge's quality only breaks ties** in the mixed list. Mixing keeps ranks, not how well each page matched, so weighing quality in let a good page that barely matched overtake the only right answer.

## Commands

Everything is one command, `mccrawl`; setting it up is in [Get started](#get-started). The `seeds/` paths below are relative to the project folder.

<img src="assets/help.jpg" width="720" alt="mccrawl --help: the commands crawl, judge, compare, index, search, mockweb and bench, the options, and four examples">

### Crawl

```sh
# Real sites, the links most likely to lead to good pages first
# (the link guesser in ~/mccrawl-data/guesser)
mccrawl crawl --seeds seeds/technical.txt --budget 30000

# Links in the order they were found instead (breadth-first): no guesser needed
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --breadth-first

# One fetch in ten goes to a link picked at random, whatever the guesser thinks of it:
# pages to train the next guesser on. They have "priority": 1 in pages.jsonl
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --explore 0.1

# At most 60 new connections a second (for a router that struggles)
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --max-rate 60

# Split between 4 processes
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --workers 4

# Pages that stay empty until their JavaScript runs are opened in headless Chromium. Each such page
# costs one more fetch of the budget; 4 browser tabs by default, each about 100 to 300 MB of memory
mccrawl crawl --seeds seeds/technical.txt --budget 30000 --render --render-tabs 4

# Into a folder of your choice (it must not hold an earlier crawl),
# with another contact than MCCRAWL_CONTACT
mccrawl crawl --seeds seeds/technical.txt --budget 30000 \
    --out ~/mccrawl-data/my-crawl --contact you@example.com

# Carry on a crawl that was stopped or crashed, with the settings it had
mccrawl crawl --resume ~/mccrawl-data/run-<id>
```

A crawl writes `crawl-NNNNN.warc.gz` (the pages), `pages.jsonl` (one row per fetch: title, text, links, fingerprints) and `report.json` (the numbers above) to `~/mccrawl-data/` unless `--out` says otherwise, and ends by printing the command to run next. Ctrl-C stops it gracefully, saves everything and prints the command that carries it on; a second Ctrl-C quits at once, back to the last save. `--theme mocha` switches the colors.

With `--workers N`, each worker writes its own `worker-0/`, `worker-1/`, … with all of these files, and the `report.json` next to them adds them up. To read every row: `cat run-<id>/worker-*/pages.jsonl`.

With `--render`, a page that is empty until its script runs is opened again in the browser, after the site's usual wait. Its row says `"rendered": true` and has the text and links the browser showed; the web archive keeps the download, followed by the browser's version as a `conversion` record. If the browser fails, the row keeps the download and `render_error` says why.

Bot checks ("Just a moment...", or a 403) are noticed and never got past: the row says `"bot_check": true`, its links aren't followed, the site's wait doubles, and five in a row drop the site. The same goes for a site that turns the browser away.

### Judge and compare crawls

```sh
# Every page's chance of being good
mccrawl judge ~/mccrawl-data/run-<id>

# Good pages per fetch, side by side
mccrawl compare ~/mccrawl-data/run-<id> ~/mccrawl-data/run-<other-id>
```

`judge` writes `scored.jsonl` (each page's main text, language, and whether it is a copy) and `judged.jsonl` (the judge's p) into the crawl's folder. `compare` and `index` judge a crawl first when it has never been judged, or was carried on since; `judge` always judges again. `compare` cuts the crawls to the shortest, so they are compared at the same budget.

### Search

```sh
# Into ~/mccrawl-data/search, replacing it; or into another folder
mccrawl index ~/mccrawl-data/run-<id> ~/mccrawl-data/run-<other-id>
mccrawl index ~/mccrawl-data/run-<id> --out ~/mccrawl-data/my-index

mccrawl search "how does Raft elect a leader"
mccrawl search "EADDRINUSE" -n 5 --by keywords     # or --by meaning; 10 results by default
mccrawl search "how does Raft elect a leader" --fast     # without the reranker: much faster
mccrawl search "how does Raft elect a leader" --index ~/mccrawl-data/my-index
```

A page in several crawls is kept once, from the crawl given last. Each result shows its **match** (how sure the reranker is that the page answers: green from 0.7, yellow from 0.3, red below), its **quality** (the judge's p), its address and the sentence that matches best. The first search downloads the reranker, [Qwen3-Reranker-0.6B](https://huggingface.co/Qwen/Qwen3-Reranker-0.6B) (1.2 GB, Apache 2.0), from Hugging Face.

### Run the tests

```sh
# Every test, or one file: here, the proof that it stays polite
cargo test
cargo test --test politeness

# A crawl's web archive, read by an independent library
.venv/bin/python tests/warc_check.py ~/mccrawl-data/run-<id>
```

### The fake web and speed tests

```sh
# Serve the fake web, to point a crawl at it (it prints a curl example)
mccrawl mockweb --hosts 10000 --port 8080

# Speed tests, each against a fake web of its own inside McCrawl
mccrawl bench --mode raw --concurrency 64,256,1024
mccrawl bench --mode polite
mccrawl bench --mode raw --workers 1,2,4,8 --concurrency 256
```

A bench run leaves several GB of pages in `~/mccrawl-data/bench-<time>`: delete it once read.

### Train the judge and the guesser again

In the order part 3 was built, with the Python scripts themselves: these are rare research steps. They read `data/`, which isn't in the repository: the crawled pages' text and the hand ratings. The ratings, without the pages' text, are [on Hugging Face](https://huggingface.co/datasets/Armaan-king/mccrawl-ratings).

```sh
# 1. Score saved pages (newest crawl first), then rate 300 of them by hand, 0 to 3, by ml/rubric.md
.venv/bin/python ml/score.py ~/mccrawl-data/run-<newest> ~/mccrawl-data/run-<older> --out data/pages.jsonl
.venv/bin/python ml/rate.py data/pages.jsonl data/rastings.jsonl

# 2. Claude's ratings (ml/label.py), checked blind against yours
.venv/bin/python ml/compare.py data/claude_ratings.jsonl

# 3. The judge: train it, the locked test (runs once, then only shows its result), judge every page
HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py train
HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py test
HF_HUB_OFFLINE=1 .venv/bin/python ml/judge.py score

# 4. The guesser: every link and how good its page was,
#    from those crawls and from any crawl judged on its own
.venv/bin/python ml/links.py ~/mccrawl-data/run-<newest> ~/mccrawl-data/run-<older> --out data/links.jsonl
D=~/mccrawl-data/run-<id>
.venv/bin/python ml/links.py $D --pages $D/scored.jsonl --scores $D/judged.jsonl --out data/links-NAME.jsonl
#    train it, the locked test (once), and hand it to the crawler (~/mccrawl-data/guesser)
HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py train data/links.jsonl data/links-*.jsonl
HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py test
HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py export
```

### Try every part on one crawl

The tests, a crawl from sites the guesser didn't learn from, its archive checked, judged and compared, then searched. Expect about 20 minutes, most of it judging: the 25 December crawl, three times as big, took 26 minutes to judge.

```sh
cargo build --release && cargo test
mccrawl crawl --seeds seeds/unseen.txt --budget 10000 --render --out ~/mccrawl-data/final-test
.venv/bin/python tests/warc_check.py ~/mccrawl-data/final-test
mccrawl compare ~/mccrawl-data/final-test
mccrawl index ~/mccrawl-data/final-test --out ~/mccrawl-data/search-final-test
mccrawl search "how does Raft elect a leader" --index ~/mccrawl-data/search-final-test
mccrawl search "GOMAXPROCS" -n 5 --index ~/mccrawl-data/search-final-test
```

Good looks like: every `test result` ok; the archive check without errors; about 55 to 65 good pages per 100 fetches (58 to 64 in the crawls above); Raft pages first, and GOMAXPROCS with a match near 1.00. For the guesser against breadth-first, crawl again with `--breadth-first --out ~/mccrawl-data/final-bfs` and give both folders to `mccrawl compare`.

## The plan

### Five parts

Each part gets its own design, plan and build.

```mermaid
flowchart LR
    SP1["1 · Core crawler<br/>fast and polite<br/>(done)"]:::done
    SP2["2 · Scale out<br/>split the crawl, survive<br/>crashes, to-do list on disk<br/>(done)"]:::done
    SP3["3 · Smart crawling (ML)<br/>guess which links lead<br/>to good pages<br/>(done)"]:::done
    SP4["4 · JavaScript sites<br/>render pages that need<br/>a real browser<br/>(done)"]:::done
    SP5["5 · Search<br/>by meaning and keywords,<br/>reranked<br/>(done)"]:::done
    SP1 --> SP2 --> SP3 --> SP4 --> SP5

    classDef done fill:#d4edda,stroke:#28a745,color:#000
```

### Part 1, step by step

Each box is one step, and its tests are written before its code. An arrow from A to B means B is built on A. Green means done.

```mermaid
flowchart TD
    urlnorm["1 · URL cleanup<br/>one spelling per page"]:::done
    dedup["2 · Repeat detection<br/>seen URLs, page fingerprints"]:::done
    robots["3 · robots.txt rules"]:::done
    frontier["4–5 · To-do list<br/>+ politeness timing"]:::done
    parse["6 · Page reader<br/>links, title, text"]:::done
    mockweb["7 · Fake web for testing"]:::done
    fetch["8 · Downloader"]:::done
    store["9 · Saving to disk"]:::done
    metrics["10 · Stats and report"]:::done
    crawler["11 · Crawler<br/>connects everything"]:::done
    cli["12 · Command line"]:::done
    proof["13 · Test that proves<br/>it is polite"]:::done
    bench["14 · Speed tests<br/>+ finding slow spots"]:::done
    real["15 · Real crawl of<br/>technical websites"]:::done

    urlnorm --> frontier
    dedup --> frontier
    robots --> frontier
    urlnorm --> parse
    dedup --> store
    frontier --> crawler
    parse --> crawler
    fetch --> crawler
    store --> crawler
    metrics --> crawler
    crawler --> cli
    mockweb --> cli
    cli --> proof --> bench --> real

    classDef done fill:#d4edda,stroke:#28a745,color:#000
```

## Folders

```
src/        the crawler's code, one file per box above
tests/      the tests, one file per code file
seeds/      the starting sites for the real crawl
ml/         Python: the judge, the link guesser, comparing crawls, and search
assets/     the pictures and videos in this README, and record.py, which records the videos
```

## License

McCrawl is under the [Apache 2.0 license](LICENSE). The models it uses have their own licenses, listed in [How it works](#from-starting-sites-to-answers).
