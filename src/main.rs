//! The `mccrawl` command: `crawl` the web from a seeds file, `judge` and `compare` crawls, `index`
//! them and `search` them, serve the synthetic `mockweb`, or `bench` the crawler against it.
//! Judging, comparing and search run the Python scripts in `ml/` with the project's `.venv`.

use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{IsTerminal, Write as _},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{
    Args, CommandFactory, Parser, Subcommand, ValueEnum, builder::NonEmptyStringValueParser,
    error::ErrorKind, value_parser,
};
use mccrawl::{
    checkpoint,
    crawler::{self, BoxError, CrawlConfig},
    guesser,
    metrics::{self, Progress, Report},
    mockweb::{self, MockConfig},
    ui::{self, Dashboard, Hit, Live, Paint, Theme},
    workers,
};
use serde::Serialize;
use tokio::sync::watch;

/// When stderr isn't a terminal, a plain progress line comes this often.
const PLAIN_EVERY: Duration = Duration::from_secs(5);

/// The project folder, with the Python half (`ml/`, `.venv/`); its scripts read `data/` from here.
const PROJECT: &str = env!("CARGO_MANIFEST_DIR");

/// The examples below the commands; `{h}` and `{h:#}` turn the header style on and off.
const EXAMPLES: &str = "{h}Examples:{h:#}
  mccrawl crawl --seeds seeds/technical.txt --budget 10000 --render
  mccrawl index ~/mccrawl-data/run-1797169571
  mccrawl search \"how does Raft elect a leader\"
  mccrawl compare ~/mccrawl-data/run-1797169571 ~/mccrawl-data/run-1797170000";

#[derive(Parser)]
#[command(name = "mccrawl", version, about = "A fast, polite web crawler.",
          after_help = EXAMPLES.replace("{h}", &header(false)).replace("{h:#}", &header(true)),
          styles = ui::help_styles())]
struct Cli {
    /// Color theme
    #[arg(long, value_enum, default_value_t, global = true)]
    theme: Theme,
    #[command(subcommand)]
    command: Command,
}

// -----------------------------------------------------------------------------

/// The codes that turn the help's header style on, or off with `reset`. Clap leaves them out
/// when the help doesn't go to a terminal.
fn header(reset: bool) -> String {
    let style = ui::help_styles().get_header().to_owned();
    if reset {
        style.render_reset().to_string()
    } else {
        style.render().to_string()
    }
}

// -----------------------------------------------------------------------------

#[derive(Subcommand)]
enum Command {
    /// Crawl the web, starting from a file of seed URLs
    Crawl(CrawlArgs),
    /// Judge every page of crawls: the chance, from 0 to 1, that it is good
    Judge(Crawls),
    /// Compare crawls by how many good pages they found for their fetches (judging them first)
    Compare(Crawls),
    /// Make the search index from crawls (judging them first)
    Index(IndexArgs),
    /// Search the index by meaning and by keywords, best answers first
    Search(SearchArgs),
    /// Serve the synthetic test web on localhost until Ctrl-C
    Mockweb(MockArgs),
    /// Measure crawl speed against an in-process mock web
    Bench(BenchArgs),
    /// One process of a crawl with `--workers`, run by that crawl
    #[command(hide = true)]
    Worker,
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct CrawlArgs {
    /// File with one seed URL per line; `#` starts a comment
    #[arg(long, required_unless_present = "resume")]
    seeds: Option<PathBuf>,
    /// URL or email address where site owners can reach you; it goes in the User-Agent. Set
    /// MCCRAWL_CONTACT to give it once for every crawl
    #[arg(long)]
    contact: Option<String>,
    /// Carry on a crawl that was stopped or crashed, with the settings it had
    #[arg(long, value_name = "DIR", conflicts_with_all = [
        "seeds", "contact", "out", "budget", "concurrency", "per_host_cap", "min_delay_ms",
        "max_rate", "workers", "save_every_ms", "guesser", "breadth_first",
        "explore", "render", "render_tabs",
    ])]
    resume: Option<PathBuf>,
    /// Output directory, which must not hold an earlier crawl [default: ~/mccrawl-data/run-<unix time>]
    #[arg(long)]
    out: Option<PathBuf>,
    /// Page fetches to make, retries and redirects included
    #[arg(long, default_value_t = 100_000, value_parser = value_parser!(u64).range(1..))]
    budget: u64,
    /// Fetches in flight at once
    // Home-network limit: more slots overload a home router. Measured 2026-12-13 on home Wi-Fi:
    // 128 slots ran with no outages, while 256 and 512 took the network down every ~2 min and
    // still averaged the same ~65 pages/s. Raise it on a server or data-centre link.
    #[arg(long, default_value_t = 128, value_parser = value_parser!(u32).range(1..))]
    concurrency: u32,
    /// Most pages fetched from one host
    #[arg(long, default_value_t = 500, value_parser = value_parser!(u32).range(1..))]
    per_host_cap: u32,
    /// Least time between two requests to one host, in ms (at most a day)
    #[arg(long, default_value_t = 1000, value_parser = value_parser!(u64).range(..=86_400_000))]
    min_delay_ms: u64,
    /// Most fetches started per second, each a new connection [default: no limit]
    #[arg(long, value_parser = rate)]
    max_rate: Option<f64>,
    /// Processes to split the sites between; they share the budget, the slots and the rate
    #[arg(long, default_value_t = 1, value_parser = value_parser!(u32).range(1..=256))]
    workers: u32,
    /// Time between two saves, in ms (at most a day); a crash loses what came after the last one
    #[arg(long, default_value_t = 60_000, value_parser = value_parser!(u64).range(1..=86_400_000))]
    save_every_ms: u64,
    /// Link guesser that orders the crawl, best links first (`ml/guesser.py export`) [default: ~/mccrawl-data/guesser]
    #[arg(long, value_name = "DIR")]
    guesser: Option<PathBuf>,
    /// Fetch links in the order found (by depth) instead of by the guesser
    #[arg(long, conflicts_with = "guesser")]
    breadth_first: bool,
    /// Share of the fetches for links picked at random, from 0 to 1, to train the next guesser on:
    /// 0.1 is one in ten. They have priority 1 in pages.jsonl
    #[arg(long, value_name = "SHARE", default_value_t = 0.0, value_parser = share)]
    explore: f64,
    /// Open pages that need JavaScript in headless Chromium, which must be installed. Each costs
    /// one more fetch of the budget
    #[arg(long)]
    render: bool,
    /// Browser tabs open at once with --render, each roughly 100 to 300 MB of memory
    #[arg(long, value_name = "N", default_value_t = 4, requires = "render",
          value_parser = value_parser!(u32).range(1..=64))]
    render_tabs: u32,
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct Crawls {
    /// Crawl folders, such as ~/mccrawl-data/run-1797169571
    #[arg(required = true, value_name = "CRAWL")]
    crawls: Vec<PathBuf>,
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct IndexArgs {
    #[command(flatten)]
    crawls: Crawls,
    /// Where the index goes, replacing the one there [default: ~/mccrawl-data/search]
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct SearchArgs {
    /// What to look for: a question, words, or a name such as EADDRINUSE
    #[arg(value_parser = NonEmptyStringValueParser::new())]
    question: String,
    /// Results to show
    #[arg(short, default_value_t = 10, value_parser = value_parser!(u32).range(1..))]
    n: u32,
    /// Look by meaning, by keywords, or both
    #[arg(long, value_enum, default_value_t = By::Both)]
    by: By,
    /// Skip the reranker: much faster, a little less accurate
    #[arg(long)]
    fast: bool,
    /// The index to search [default: ~/mccrawl-data/search]
    #[arg(long, value_name = "DIR")]
    index: Option<PathBuf>,
}

// -----------------------------------------------------------------------------

#[derive(Clone, Copy, ValueEnum)]
enum By {
    Both,
    Meaning,
    Keywords,
}

// -----------------------------------------------------------------------------

/// `--max-rate`: a number of fetches a second, from 0.001 to a million.
fn rate(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(r) if (0.001..=1e6).contains(&r) => Ok(r),
        _ => Err("expected a number of fetches a second, from 0.001 to 1000000".into()),
    }
}

// -----------------------------------------------------------------------------

/// `--explore`: a share from 0 to 1.
fn share(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(x) if (0.0..=1.0).contains(&x) => Ok(x),
        _ => Err("expected a share from 0 to 1, e.g. 0.1".into()),
    }
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct MockArgs {
    /// Hosts to serve, h0.mock to h<N-1>.mock
    #[arg(long, default_value_t = 10_000, value_parser = value_parser!(u32).range(1..=1_000_000))]
    hosts: u32,
    /// Port on 127.0.0.1; 0 picks a free one
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Response delay in ms: LOW..HIGH, or one number
    #[arg(long, default_value = "20..200", value_parser = parse_latency)]
    latency_ms: (u64, u64),
}

// -----------------------------------------------------------------------------

#[derive(Args)]
struct BenchArgs {
    /// Mock hosts, every one a seed
    #[arg(long, default_value_t = 10_000, value_parser = value_parser!(u32).range(1..=1_000_000))]
    hosts: u32,
    /// Page fetches per run
    #[arg(long, default_value_t = 200_000, value_parser = value_parser!(u64).range(1..))]
    pages: u64,
    #[arg(long, value_enum, default_value_t = Mode::Polite)]
    mode: Mode,
    /// Worker processes of each run, comma-separated; every concurrency runs with each
    #[arg(long, value_delimiter = ',', default_values_t = [1], value_parser = value_parser!(u32).range(1..=256))]
    workers: Vec<u32>,
    /// Concurrency of each run, comma-separated
    #[arg(long, value_delimiter = ',', default_values_t = [64, 256, 1024], value_parser = value_parser!(u32).range(1..))]
    concurrency: Vec<u32>,
    /// Output directory [default: ~/mccrawl-data/bench-<unix time>]
    #[arg(long)]
    out: Option<PathBuf>,
}

// -----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// 1 s between requests to a host and k = 5, against 20-200 ms responses
    Polite,
    /// No delays anywhere: the crawler's own ceiling
    Raw,
}

// -----------------------------------------------------------------------------

/// One bench run, as written to `bench.json`.
#[derive(Serialize)]
struct BenchRun {
    workers: u32,
    concurrency: u32,
    pages: u64,
    errors: u64,
    wall_secs: f64,
    pages_per_sec: f64,
    /// Polite mode: pages/s as a share of the most politeness allows.
    ceiling_pct: Option<f64>,
    latency_p50_ms: u32,
    latency_p99_ms: u32,
    /// This run's CPU, not the process total.
    cpu_secs: Option<f64>,
    peak_rss_mb: Option<f64>,
    stopped_early: bool,
}

// -----------------------------------------------------------------------------

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    raise_fd_limit();
    // No signal handlers here: the coordinator stops its workers, and killing one is a crash.
    if let Command::Worker = cli.command {
        workers::worker().await;
        return ExitCode::SUCCESS;
    }
    let result = match watch_signals() {
        Err(e) => Err(format!("can't watch for Ctrl-C: {e}").into()),
        Ok(stop) => match cli.command {
            Command::Crawl(a) => crawl(a, cli.theme, stop).await,
            Command::Judge(a) => judge(a, cli.theme, stop).await,
            Command::Compare(a) => compare(a, cli.theme, stop).await,
            Command::Index(a) => index(a, cli.theme, stop).await,
            Command::Search(a) => search(a, cli.theme, stop).await,
            Command::Mockweb(a) => serve_mock(a, cli.theme, stop).await,
            Command::Bench(a) => bench(a, cli.theme, stop).await,
            Command::Worker => unreachable!("handled above"),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let k = Paint::detect(cli.theme, std::io::stderr().is_terminal());
            ui::emit(&format!("{}\n", ui::error(&k, &e.to_string())));
            ExitCode::FAILURE
        }
    }
}

// -----------------------------------------------------------------------------

async fn crawl(a: CrawlArgs, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let (cfg, workers) = match &a.resume {
        Some(dir) => checkpoint::resume(dir)?,
        None => (new_crawl(&a, &k)?, a.workers as usize),
    };
    let out = cfg.out_dir.clone();
    let facts = if cfg.resume {
        k.label("carrying on · budget ")
    } else {
        let noun = if cfg.seeds.len() == 1 {
            " seed"
        } else {
            " seeds"
        };
        k.value(&ui::count(cfg.seeds.len() as u64)) + &k.label(noun) + &k.label(" · budget ")
    };
    let facts = facts
        + &k.value(&ui::count(cfg.budget))
        + &k.label(" · ")
        + &k.value(&ui::count(cfg.concurrency as u64))
        + &k.label(" slots")
        + &workers_fact(&k, workers)
        + &k.label(" · ")
        + &k.value(if cfg.guesser.is_some() {
            "guesser"
        } else {
            "breadth-first"
        })
        + &explore_fact(&k, cfg.explore)
        + &(if cfg.render > 0 {
            k.label(" · rendering")
        } else {
            String::new()
        });
    banner(
        &k,
        "crawl",
        &facts,
        &(k.label("out ") + &k.value(&tilde(&out))),
    );
    let resuming = cfg.resume;
    let report = run_live(cfg, workers, &stop, &k, "crawling")
        .await
        .map_err(|e| match explain(e, &out) {
            e if !resuming && checkpoint::load(&out).is_ok() => {
                let out = tilde(&out);
                format!("{e}\n  carry on with: mccrawl crawl --resume {out}").into()
            }
            e => e,
        })?;
    let k_out = Paint::detect(theme, std::io::stdout().is_terminal());
    print(&ui::summary(
        &k_out,
        &report,
        workers,
        *stop.borrow(),
        &tilde(&out),
    ));
    Ok(())
}

// -----------------------------------------------------------------------------

/// The settings of a crawl that starts from a seeds file.
fn new_crawl(a: &CrawlArgs, k: &Paint) -> Result<CrawlConfig, BoxError> {
    let Some(path) = &a.seeds else {
        unreachable!("clap asks for it unless there is --resume");
    };
    let contact = contact(a);
    let name = path.display();
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("can't read the seeds file {name}: {e}"))?;
    let (seeds, warnings) = crawler::parse_seeds(&text);
    for w in &warnings {
        ui::emit(&format!("{}\n", ui::warning(k, &format!("{name}: {w}"))));
    }
    if seeds.is_empty() {
        return Err(format!("no usable seed URLs in {name}").into());
    }
    let user_agent = crawler::user_agent(&contact).map_err(|e| format!("--contact: {e}"))?;
    let out = match &a.out {
        Some(out) => out.clone(),
        None => default_out("run")?,
    };
    let guesser = match (&a.guesser, a.breadth_first) {
        (_, true) => None,
        (Some(dir), false) => Some(dir.clone()),
        (None, false) => Some(
            guesser::default_dir().ok_or("HOME is not set; pass --guesser or --breadth-first")?,
        ),
    };
    if let Some(dir) = &guesser
        && !dir.join("model.bin").exists()
    {
        return Err(format!(
            "no link guesser in {}: make it with `HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py export`, \
             or crawl with --breadth-first",
            tilde(dir)
        )
        .into());
    }
    Ok(CrawlConfig {
        budget: a.budget,
        concurrency: a.concurrency as usize,
        per_host_cap: a.per_host_cap,
        min_delay: Duration::from_millis(a.min_delay_ms),
        max_rate: a.max_rate,
        save_every: Duration::from_millis(a.save_every_ms),
        user_agent,
        guesser,
        explore: a.explore,
        render: if a.render { a.render_tabs as usize } else { 0 },
        ..CrawlConfig::new(seeds, out)
    })
}

// -----------------------------------------------------------------------------

/// `--contact`, or else `MCCRAWL_CONTACT`. Without either, a usage error (exit code 2).
fn contact(a: &CrawlArgs) -> String {
    let env = std::env::var("MCCRAWL_CONTACT").ok();
    match a.contact.clone().or(env).filter(|c| !c.is_empty()) {
        Some(c) => c,
        None => {
            let mut cli = Cli::command();
            cli.build();
            let crawl = cli
                .find_subcommand_mut("crawl")
                .expect("crawl is a command");
            crawl
                .error(
                    ErrorKind::MissingRequiredArgument,
                    "--contact is needed: a URL or email address where site owners can reach \
                     you (or set MCCRAWL_CONTACT)",
                )
                .exit()
        }
    }
}

// -----------------------------------------------------------------------------

/// " · 4 workers", or nothing for an ordinary crawl.
fn workers_fact(k: &Paint, workers: usize) -> String {
    if workers == 1 {
        return String::new();
    }
    k.label(" · ") + &k.value(&workers.to_string()) + &k.label(" workers")
}

// -----------------------------------------------------------------------------

/// " · 10% random links", or nothing without `--explore`.
fn explore_fact(k: &Paint, share: f64) -> String {
    if share == 0.0 {
        return String::new();
    }
    // Rounded, as 0.07 × 100 is 7.000000000000001.
    let percent = (share * 1e4).round() / 100.0;
    k.label(" · ") + &k.value(&format!("{percent}%")) + &k.label(" random links")
}

// -----------------------------------------------------------------------------

async fn judge(a: Crawls, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let dirs = crawl_dirs(&a.crawls)?;
    banner(&k, "judge", &crawls_fact(&k, &dirs), &places(&k, &dirs));
    for dir in &dirs {
        judge_one(&k, dir, &stop).await?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------

async fn compare(a: Crawls, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let dirs = crawl_dirs(&a.crawls)?;
    let facts = crawls_fact(&k, &dirs) + &k.label(" · good = the judge's p ≥ 0.5");
    banner(&k, "compare", &facts, &places(&k, &dirs));
    judge_unjudged(&k, &dirs, &stop).await?;
    let args: Vec<OsString> = dirs.iter().map(|d| d.into()).collect();
    python("harvest", &args, &stop, false).await?;
    Ok(())
}

// -----------------------------------------------------------------------------

async fn index(a: IndexArgs, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let dirs = crawl_dirs(&a.crawls.crawls)?;
    let out = match &a.out {
        Some(out) => std::path::absolute(out)?,
        None => data_dir("search")?,
    };
    let place = k.label("into ") + &k.value(&tilde(&out));
    banner(&k, "index", &crawls_fact(&k, &dirs), &place);
    judge_unjudged(&k, &dirs, &stop).await?;
    step(
        &k,
        "reading the pages for their meaning and their words",
        None,
    );
    let mut args: Vec<OsString> = vec!["index".into()];
    args.extend(dirs.iter().map(|d| d.into()));
    args.extend(["--out".into(), out.clone().into()]);
    python("search", &args, &stop, false).await?;
    let k_out = Paint::detect(theme, std::io::stdout().is_terminal());
    print(&[format!(
        "  {} {}",
        k_out.label("next "),
        k_out.value(&search_command(&a.out, "\"your question\""))
    )]);
    Ok(())
}

// -----------------------------------------------------------------------------

async fn search(a: SearchArgs, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let index = match &a.index {
        Some(dir) => std::path::absolute(dir)?,
        None => data_dir("search")?,
    };
    let (by, word) = match a.by {
        By::Both => ("by meaning and keywords", "both"),
        By::Meaning => ("by meaning", "meaning"),
        By::Keywords => ("by keywords", "keywords"),
    };
    let facts = k.value(by) + &k.label(if a.fast { " · fast" } else { " · reranked" });
    banner(
        &k,
        "search",
        &facts,
        &(k.label("in ") + &k.value(&tilde(&index))),
    );
    let mut args: Vec<OsString> = vec!["query".into(), a.question.clone().into()];
    args.extend([
        "--index".into(),
        index.into(),
        "-n".into(),
        a.n.to_string().into(),
    ]);
    args.extend(["--by".into(), word.into()]);
    if a.fast {
        args.push("--no-rerank".into());
    }
    args.push("--json".into());
    if k.color() {
        ui::emit(&format!("  {}", k.label("searching…")));
    }
    let found = python("search", &args, &stop, true).await;
    if k.color() {
        ui::emit("\r\x1b[2K");
    }
    let hits = String::from_utf8_lossy(&found?)
        .lines()
        .map(serde_json::from_str::<Hit>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("ml/search.py gave a result McCrawl can't read: {e}"))?;
    let terminal = std::io::stdout().is_terminal();
    let k_out = Paint::detect(theme, terminal);
    print(&ui::hits(&k_out, &hits, ui::columns().filter(|_| terminal)));
    Ok(())
}

// -----------------------------------------------------------------------------

/// The search command for an index: `--index` only if it isn't the usual one.
fn search_command(out: &Option<PathBuf>, question: &str) -> String {
    match out {
        Some(dir) => format!("mccrawl search {question} --index {}", tilde(dir)),
        None => format!("mccrawl search {question}"),
    }
}

// -----------------------------------------------------------------------------

/// Crawl folders as given, made absolute (the scripts run from the project folder). Each must
/// hold a finished or stopped crawl, which has a `report.json`.
fn crawl_dirs(given: &[PathBuf]) -> Result<Vec<PathBuf>, BoxError> {
    given
        .iter()
        .map(|p| {
            let dir = std::path::absolute(p)?;
            if !dir.join("report.json").is_file() {
                return Err(format!(
                    "{} holds no crawl: there is no report.json in it",
                    tilde(&dir)
                )
                .into());
            }
            Ok(dir)
        })
        .collect()
}

// -----------------------------------------------------------------------------

/// "1 crawl" or "3 crawls".
fn crawls_fact(k: &Paint, dirs: &[PathBuf]) -> String {
    let noun = if dirs.len() == 1 { " crawl" } else { " crawls" };
    k.value(&dirs.len().to_string()) + &k.label(noun)
}

// -----------------------------------------------------------------------------

/// The first crawl folder, and how many more.
fn places(k: &Paint, dirs: &[PathBuf]) -> String {
    let more = match dirs.len() {
        1 => String::new(),
        n => k.label(&format!(" and {} more", n - 1)),
    };
    k.value(&tilde(&dirs[0])) + &more
}

// -----------------------------------------------------------------------------

/// Judges the crawls that need it: never judged, or carried on since.
async fn judge_unjudged(
    k: &Paint,
    dirs: &[PathBuf],
    stop: &watch::Receiver<bool>,
) -> Result<(), BoxError> {
    for dir in dirs.iter().filter(|d| unjudged(d)) {
        judge_one(k, dir, stop).await?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------

/// Whether a crawl has to be judged: `scored.jsonl` or `judged.jsonl` is missing, or the crawl
/// ended (wrote `report.json`) after it was judged.
fn unjudged(dir: &Path) -> bool {
    let modified = |f: &str| {
        std::fs::metadata(dir.join(f))
            .and_then(|m| m.modified())
            .ok()
    };
    match (
        modified("scored.jsonl"),
        modified("judged.jsonl"),
        modified("report.json"),
    ) {
        (Some(_), Some(judged), Some(ended)) => judged < ended,
        _ => true,
    }
}

// -----------------------------------------------------------------------------

/// Reads a crawl's pages (`ml/score.py`: main text, language, copies) into `scored.jsonl`,
/// then judges them (`ml/judge.py score`) into `judged.jsonl`, both in the crawl's folder.
async fn judge_one(k: &Paint, dir: &Path, stop: &watch::Receiver<bool>) -> Result<(), BoxError> {
    let (scored, judged) = (dir.join("scored.jsonl"), dir.join("judged.jsonl"));
    step(k, "reading the pages of", Some(dir));
    let args = [dir.into(), "--out".into(), scored.clone().into()];
    python("score", &args, stop, false).await?;
    step(k, "judging them", None);
    let args = ["score".into(), scored.into(), judged.into()];
    python("judge", &args, stop, false).await?;
    Ok(())
}

// -----------------------------------------------------------------------------

/// One step of a longer job, on stderr: "  ▸ judging them".
fn step(k: &Paint, what: &str, dir: Option<&Path>) {
    let dir = dir
        .map(|d| format!(" {}", k.value(&tilde(d))))
        .unwrap_or_default();
    ui::emit(&format!("  {} {}{dir}\n", k.accent("▸"), k.label(what)));
}

// -----------------------------------------------------------------------------

/// Runs `ml/<script>.py` with the project's Python (`MCCRAWL_PYTHON` if set) from the project
/// folder. Its output goes to the terminal, or with `capture` its stdout comes back.
async fn python(
    script: &str,
    args: &[OsString],
    stop: &watch::Receiver<bool>,
    capture: bool,
) -> Result<Vec<u8>, BoxError> {
    let project = Path::new(PROJECT);
    let python = match std::env::var_os("MCCRAWL_PYTHON").filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => {
            let venv = project.join(".venv");
            if !venv.join("bin/python").exists() {
                return Err(format!(
                    "no Python environment in {}: make it with `python3 -m venv .venv && \
                     .venv/bin/pip install -r ml/requirements.txt` in {}",
                    tilde(&venv),
                    tilde(project)
                )
                .into());
            }
            venv.join("bin/python")
        }
    };
    let script = format!("ml/{script}.py");
    let mut cmd = tokio::process::Command::new(&python);
    cmd.arg(project.join(&script))
        .args(args)
        .current_dir(project);
    if capture {
        cmd.stdout(Stdio::piped());
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("can't run {}: {e}", tilde(&python)))?;
    let out = child.wait_with_output().await?;
    if *stop.borrow() {
        return Err(format!("stopped during {script}").into());
    }
    if !out.status.success() {
        return Err(format!("{script} stopped with an error (above)").into());
    }
    Ok(out.stdout)
}

// -----------------------------------------------------------------------------

async fn serve_mock(
    a: MockArgs,
    theme: Theme,
    stop: watch::Receiver<bool>,
) -> Result<(), BoxError> {
    let (lo, hi) = a.latency_ms;
    let cfg = MockConfig {
        hosts: a.hosts,
        latency_ms: a.latency_ms,
        ..MockConfig::default()
    };
    let web = mockweb::start(cfg, a.port)
        .await
        .map_err(|e| format!("can't listen on 127.0.0.1:{}: {e}", a.port))?;
    let k = Paint::detect(theme, std::io::stdout().is_terminal());
    let facts = k.value(&ui::count(a.hosts.into()))
        + &k.label(" hosts · latency ")
        + &k.value(&format!("{lo}..{hi} ms"));
    let place = k.label("on ") + &k.value(&web.addr.to_string());
    let (host, port) = (mockweb::host_name(4.min(a.hosts - 1)), web.addr.port());
    let mut lines = ui::banner(&k, "mockweb", &facts, &place);
    lines.push(String::new());
    lines.push(format!(
        "  {}  curl --resolve {host}:{port}:127.0.0.1 http://{host}:{port}/p/1",
        k.label("try ")
    ));
    lines.push(format!("  {}  ctrl-c", k.label("stop")));
    print(&lines);
    stopped(stop).await;
    Ok(())
}

// -----------------------------------------------------------------------------

async fn bench(a: BenchArgs, theme: Theme, stop: watch::Receiver<bool>) -> Result<(), BoxError> {
    let k = Paint::detect(theme, std::io::stderr().is_terminal());
    let raw = a.mode == Mode::Raw;
    let defaults = MockConfig::default();
    let mock = MockConfig {
        hosts: a.hosts,
        latency_ms: if raw { (0, 0) } else { defaults.latency_ms },
        ..defaults
    };
    let (min_delay, delay_factor) = if raw {
        (Duration::ZERO, 0.0)
    } else {
        (Duration::from_secs(1), 5.0)
    };
    let ceiling = (!raw).then(|| mockweb::politeness_ceiling(&mock, min_delay));
    let out = match a.out {
        Some(out) => out,
        None => default_out("bench")?,
    };
    // Checked now, not after a long bench.
    if out.join("bench.json").exists() {
        return Err(format!("{} already holds a bench; pick another --out", tilde(&out)).into());
    }
    let mode = if raw { "raw" } else { "polite" };
    let facts = k.value(&ui::count(a.hosts.into()))
        + &k.label(" mock hosts · ")
        + &k.value(&ui::count(a.pages))
        + &k.label(" pages a run · ")
        + &k.value(mode);
    banner(
        &k,
        "bench",
        &facts,
        &(k.label("out ") + &k.value(&tilde(&out))),
    );
    let web = mockweb::start(mock.clone(), 0).await?;

    let mut runs = Vec::new();
    let plan = a.workers.iter().flat_map(|&w| {
        let with = a.concurrency.iter();
        with.map(move |&c| (w, c))
    });
    let total = a.workers.len() * a.concurrency.len();
    for (i, (w, c)) in plan.enumerate() {
        if *stop.borrow() {
            break;
        }
        // Linux resets the peak RSS on this write, so each run reports its own.
        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let cpu_before = metrics::cpu_secs();
        let cfg = CrawlConfig {
            budget: a.pages,
            concurrency: c as usize,
            min_delay,
            delay_factor,
            user_agent: "McCrawl/0.1 (+bench)".into(),
            resolve: web.resolve_overrides(),
            ..CrawlConfig::new(web.seeds(a.hosts), out.join(format!("{}-w{w}-c{c}", i + 1)))
        };
        let title = format!(
            "bench{} · {} slots · {}/{total}",
            workers_fact(&Paint::new(theme, false), w as usize),
            ui::count(c.into()),
            i + 1,
        );
        let r = run_live(cfg, w as usize, &stop, &k, &title)
            .await
            .map_err(|e| explain(e, &out))?;
        let run = BenchRun {
            workers: w,
            concurrency: c,
            pages: r.pages,
            errors: r.errors.values().sum(),
            wall_secs: r.wall_secs,
            pages_per_sec: r.pages_per_sec,
            ceiling_pct: ceiling.map(|top| r.pages_per_sec / top * 100.0),
            latency_p50_ms: r.latency_p50_ms,
            latency_p99_ms: r.latency_p99_ms,
            cpu_secs: cpu_before.zip(r.cpu_secs).map(|(a, b)| b - a),
            peak_rss_mb: r.peak_rss_mb,
            stopped_early: *stop.borrow(),
        };
        let share = run
            .ceiling_pct
            .map(|p| k.label(" · ") + &k.value(&format!("{p:.1}%")) + &k.label(" of ceiling"))
            .unwrap_or_default();
        ui::emit(&format!(
            "  {} {}{}{}{}{}{}{}\n",
            k.good("✓"),
            k.value(&ui::count(c.into())),
            k.label(" slots") + &workers_fact(&k, w as usize) + &k.label(" · "),
            k.value(&format!("{:.1}", run.pages_per_sec)),
            k.label(" pages/s"),
            share,
            k.label(" · p99 "),
            k.value(&ui::ms(run.latency_p99_ms)),
        ));
        runs.push(run);
    }

    let json = serde_json::json!({
        "mode": mode,
        "hosts": a.hosts,
        "pages_per_run": a.pages,
        "min_delay_secs": min_delay.as_secs_f64(),
        "delay_factor": delay_factor,
        "mock_latency_ms": [mock.latency_ms.0, mock.latency_ms.1],
        "ceiling_pages_per_sec": ceiling,
        "runs": runs,
    });
    std::fs::create_dir_all(&out)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out.join("bench.json"))?
        .write_all(&serde_json::to_vec_pretty(&json)?)?;

    let mut head = vec!["workers", "slots", "pages/s"];
    if !raw {
        head.push("% of ceiling");
    }
    head.extend(["p50 ms", "p99 ms", "CPU s", "peak RSS MiB"]);
    let opt = |v: Option<f64>, digits: usize| v.map_or("-".into(), |v| format!("{v:.digits$}"));
    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|r| {
            let mut row = vec![
                r.workers.to_string(),
                r.concurrency.to_string(),
                format!("{:.1}", r.pages_per_sec),
            ];
            if !raw {
                row.push(opt(r.ceiling_pct, 1));
            }
            row.extend([
                r.latency_p50_ms.to_string(),
                r.latency_p99_ms.to_string(),
                opt(r.cpu_secs, 1),
                opt(r.peak_rss_mb, 0),
            ]);
            row
        })
        .collect();
    let k_out = Paint::detect(theme, std::io::stdout().is_terminal());
    print(&ui::table(&k_out, &head, &rows));
    Ok(())
}

// -----------------------------------------------------------------------------

/// Runs a crawl, in this process or split between `workers`, and shows its progress on stderr:
/// the live panel in a terminal, otherwise a plain line every few seconds.
async fn run_live(
    mut cfg: CrawlConfig,
    workers: usize,
    stop: &watch::Receiver<bool>,
    k: &Paint,
    title: &str,
) -> Result<Report, BoxError> {
    let (tx, rx) = watch::channel(Progress::default());
    cfg.progress = Some(tx);
    let dash = Dashboard::new(*k, title, cfg.budget, cfg.concurrency);
    let view = tokio::spawn(show(rx, dash, k.color()));
    let stop = stopped(stop.clone());
    let result = if workers == 1 {
        crawler::run(cfg, stop).await
    } else {
        workers::run(cfg, workers, &std::env::current_exe()?, stop).await
    };
    let _ = view.await; // it ends once `run` has dropped the sender
    result
}

// -----------------------------------------------------------------------------

async fn show(mut rx: watch::Receiver<Progress>, mut dash: Dashboard, live: bool) {
    if !live {
        let mut next = PLAIN_EVERY;
        while rx.changed().await.is_ok() {
            let p = rx.borrow_and_update().clone();
            if p.elapsed >= next {
                ui::emit(&format!("{}\n", dash.plain(&p)));
                next = p.elapsed + PLAIN_EVERY;
            }
        }
        return;
    }
    let mut screen = Live::start();
    // New numbers come 4 times a second; the spinner turns 10 times, so a long save at the
    // end doesn't look like a hang.
    let mut frames = tokio::time::interval(Duration::from_millis(100));
    let mut last: Option<Progress> = None;
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break; // `run` returned; dropping `screen` erases the panel
                }
                let p = rx.borrow_and_update().clone();
                dash.update(&p, p.cpu_secs);
                last = Some(p);
            }
            _ = frames.tick() => dash.tick(),
        }
        if let Some(p) = &last {
            let mut lines = dash.panel(p, p.peak_rss_mb);
            if !ui::fits(lines.len()) {
                lines = vec![dash.line(p)];
            }
            screen.draw(&lines);
        }
    }
}

// -----------------------------------------------------------------------------

/// Watches Ctrl-C and SIGTERM for the whole process. The first turns the flag on, which
/// stops the crawl gracefully; a second quits at once.
fn watch_signals() -> std::io::Result<watch::Receiver<bool>> {
    let (tx, rx) = watch::channel(false);
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut int = signal(SignalKind::interrupt())?;
        let mut term = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
            tx.send_replace(true);
            tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
            quit_now();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        tx.send_replace(true);
        let _ = tokio::signal::ctrl_c().await;
        quit_now();
    });
    Ok(rx)
}

// -----------------------------------------------------------------------------

fn quit_now() -> ! {
    ui::emit(ui::RESTORE);
    ui::emit("\nforced stop: the output may be incomplete\n");
    std::process::exit(130)
}

// -----------------------------------------------------------------------------

/// Completes once a stop is asked for; never, if the signal watcher is gone.
async fn stopped(mut stop: watch::Receiver<bool>) {
    if stop.wait_for(|&s| s).await.is_err() {
        std::future::pending::<()>().await;
    }
}

// -----------------------------------------------------------------------------

/// The banner on stderr, then a blank line.
fn banner(k: &Paint, command: &str, facts: &str, place: &str) {
    for line in ui::banner(k, command, facts, place) {
        ui::emit(&format!("{line}\n"));
    }
    ui::emit("\n");
}

// -----------------------------------------------------------------------------

/// Lines to stdout, ignoring errors (a closed pipe mustn't panic).
fn print(lines: &[String]) {
    let mut out = std::io::stdout().lock();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

// -----------------------------------------------------------------------------

/// I/O errors don't say which file they were about; this adds the output directory.
fn explain(e: BoxError, out: &Path) -> BoxError {
    match e.downcast_ref::<std::io::Error>() {
        Some(io) if io.kind() == std::io::ErrorKind::AlreadyExists => format!(
            "{} already holds crawl output; pick another --out",
            tilde(out)
        )
        .into(),
        Some(io) => format!("{io} (output in {})", tilde(out)).into(),
        None => e,
    }
}

// -----------------------------------------------------------------------------

fn default_out(kind: &str) -> Result<PathBuf, BoxError> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    data_dir(&format!("{kind}-{secs}"))
}

// -----------------------------------------------------------------------------

/// `~/mccrawl-data/<name>`.
fn data_dir(name: &str) -> Result<PathBuf, BoxError> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or("HOME is not set; name the folder with --out or --index")?;
    Ok(PathBuf::from(home).join("mccrawl-data").join(name))
}

// -----------------------------------------------------------------------------

/// `path` with the home directory written as `~`.
fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

// -----------------------------------------------------------------------------

/// "20..200" or "50", in ms, at most a minute.
fn parse_latency(s: &str) -> Result<(u64, u64), String> {
    let (lo, hi) = s.split_once("..").unwrap_or((s, s));
    let ms = |v: &str| {
        v.trim()
            .parse::<u64>()
            .map_err(|_| format!("{v:?} is not a whole number of milliseconds"))
    };
    let (lo, hi) = (ms(lo)?, ms(hi)?);
    if lo > hi {
        return Err(format!("{lo} is above {hi}"));
    }
    if hi > 60_000 {
        return Err("at most 60000 ms".into());
    }
    Ok((lo, hi))
}

// -----------------------------------------------------------------------------

/// Every fetch slot holds a socket, so lift the soft open-file limit to the hard one (often
/// 1,024 → 500k+), instead of failing at high concurrency.
fn raise_fd_limit() {
    #[cfg(unix)]
    // SAFETY: getrlimit and setrlimit only read and write the rlimit they are given.
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 && lim.rlim_cur < lim.rlim_max {
            lim.rlim_cur = lim.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}
