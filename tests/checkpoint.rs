//! Crawls that are stopped or killed, and resumed: every page ends up in the output exactly
//! once, no site is contacted too soon, and the report covers all the runs. Linux only: the
//! tests find the worker processes through `/proc`.
#![cfg(target_os = "linux")]

use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use flate2::read::MultiGzDecoder;
use mccrawl::checkpoint;
use mccrawl::crawler::{self, BoxError, CrawlConfig};
use mccrawl::metrics::Report;
use mccrawl::workers;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::future::{IntoFuture, pending};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const BIN: &str = env!("CARGO_BIN_EXE_mccrawl");
/// No test crawl should take this long; past it, the crawl is reported as hung.
const LIMIT: Duration = Duration::from_secs(30);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn out_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mccrawl-checkpoint-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The directories with the output of a crawl: itself, or its workers'.
fn parts(out: &Path) -> Vec<PathBuf> {
    let workers: Vec<_> = (0..)
        .map(|i| out.join(format!("worker-{i}")))
        .take_while(|d| d.exists())
        .collect();
    if workers.is_empty() {
        return vec![out.to_owned()];
    }
    workers
}

fn rows(out: &Path) -> Vec<Value> {
    let read = |d: PathBuf| std::fs::read_to_string(d.join("pages.jsonl")).unwrap();
    let text: String = parts(out).into_iter().map(read).collect();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The URL of every page in the WARC files, which must all decompress to their very end.
fn archived(out: &Path) -> Vec<String> {
    let mut urls = Vec::new();
    for part in parts(out) {
        for file in std::fs::read_dir(part).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|e| e == "gz") {
                let mut text = Vec::new();
                let file = std::fs::File::open(&path).unwrap();
                MultiGzDecoder::new(file).read_to_end(&mut text).unwrap();
                let text = String::from_utf8_lossy(&text).into_owned();
                let uris = text
                    .lines()
                    .filter_map(|l| l.strip_prefix("WARC-Target-URI: "));
                urls.extend(uris.map(str::to_owned));
            }
        }
    }
    urls.sort();
    urls
}

type Log = Arc<Mutex<Vec<(String, String, Instant)>>>;

/// Sites on 127.0.0.1 and up, one per address, each on a port of its own. They answer from a
/// thread of their own and log (site, path, arrival) for every request.
struct Sites {
    addrs: Vec<SocketAddr>,
    log: Log,
}

impl Sites {
    fn requests(&self) -> Vec<(String, String, Instant)> {
        self.log.lock().unwrap().clone()
    }

    /// Page requests so far.
    fn pages(&self) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|r| r.1 != "/robots.txt").count()
    }

    fn url(&self, site: usize, path: &str) -> Url {
        Url::parse(&format!("http://{}{path}", self.addrs[site])).unwrap()
    }

    /// Fails if any site got two requests less than `gap` apart.
    fn assert_polite(&self, gap: Duration) {
        let mut last: HashMap<String, Instant> = HashMap::new();
        for (site, path, at) in self.requests() {
            if let Some(before) = last.insert(site.clone(), at) {
                let waited = at - before;
                assert!(waited >= gap, "{site}{path} came {waited:?} after the last");
            }
        }
    }
}

/// `route(addrs, site, path)` gives the status, the body (the target, for a redirect) and how
/// long to wait first.
fn serve(
    sites: u8,
    route: impl Fn(&[SocketAddr], usize, &str) -> (u16, String, Duration) + Send + Sync + 'static,
) -> Sites {
    let listeners: Vec<_> = (1..=sites)
        .map(|k| std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, k], 0))).unwrap())
        .collect();
    let addrs: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
    let log = Log::default();
    let state = Arc::new((route, addrs.clone(), log.clone()));
    let app = Router::new().fallback(move |headers: HeaderMap, uri: Uri| {
        let (state, at) = (state.clone(), Instant::now());
        async move {
            let (route, addrs, log) = &*state;
            let host = headers["host"].to_str().unwrap();
            let site = addrs.iter().position(|a| a.to_string() == host).unwrap();
            let path = uri.path().to_owned();
            log.lock()
                .unwrap()
                .push((host.to_owned(), path.clone(), at));
            let (status, body, wait) = route(addrs, site, &path);
            tokio::time::sleep(wait).await;
            answer(status, body)
        }
    });
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for l in listeners {
                l.set_nonblocking(true).unwrap();
                let l = tokio::net::TcpListener::from_std(l).unwrap();
                tokio::spawn(axum::serve(l, app.clone()).into_future());
            }
            pending::<()>().await;
        });
    });
    Sites { addrs, log }
}

fn answer(status: u16, body: String) -> Response {
    let code = StatusCode::from_u16(status).unwrap();
    if status == 301 {
        return (code, [(header::LOCATION, body)]).into_response();
    }
    (code, [(header::CONTENT_TYPE, "text/html")], body).into_response()
}

const SITES: usize = 12;
const PAGES: usize = 12;

/// 12 sites with 12 pages each, all of which can be reached within their site. Every page also
/// links to other sites, to a redirect, to one that isn't there and to one that is off limits.
fn web() -> Sites {
    serve(SITES as u8, |addrs, i, path| {
        if path == "/robots.txt" {
            return (200, "User-agent: *\nDisallow: /x/".into(), ms(1));
        }
        let (kind, n) = path[1..].split_once('/').unwrap();
        let n: usize = n.parse().unwrap();
        let to = |site: usize, kind: &str, n: usize| {
            format!("http://{}/{kind}/{n}", addrs[site % SITES])
        };
        let links = [
            to(i, "p", (n + 1) % PAGES),
            to(i, "p", (n * 5 + 3) % PAGES),
            to(i + n, "p", (n + 2) % PAGES),
            to(i + 1, "r", n % 2),
            to(i, "gone", n % 2),
            to(i, "x", n),
        ];
        let body: String = links
            .iter()
            .map(|l| format!("<a href=\"{l}\">x</a>"))
            .collect();
        match kind {
            "r" => (301, to(i, "p", n), ms(1)),
            "gone" => (404, String::new(), ms(1)),
            _ => (200, format!("page {n} of site {i} {body}"), ms(5)),
        }
    })
}

/// What a whole crawl of `web` writes: the rows' URLs and the archived pages.
fn expected(sites: &Sites) -> (Vec<String>, Vec<String>) {
    let all = |kind: &str, n: usize| -> Vec<String> {
        let urls = (0..SITES).flat_map(|i| (0..n).map(move |n| (i, n)));
        urls.map(|(i, n)| sites.url(i, &format!("/{kind}/{n}")).into())
            .collect()
    };
    let mut pages = all("p", PAGES);
    let mut rows = [pages.clone(), all("r", 2), all("gone", 2)].concat();
    pages.sort();
    rows.sort();
    (rows, pages)
}

fn urls(rows: &[Value]) -> Vec<String> {
    let mut urls: Vec<String> = rows
        .iter()
        .map(|r| r["url"].as_str().unwrap().to_owned())
        .collect();
    urls.sort();
    urls
}

/// Nothing is left that a finished crawl doesn't need.
fn assert_tidy(out: &Path) {
    for dir in parts(out).into_iter().chain([out.to_owned()]) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let good = ["pages.jsonl", "report.json", "seeds.txt"].contains(&name.as_str())
                || name.ends_with(".warc.gz")
                || name.starts_with("worker-");
            assert!(good, "{name} was left behind");
        }
    }
}

// ---------- the program, killed ----------

/// A crawl in a process of its own, killed when dropped.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    fn start(args: &[&str]) -> Self {
        let mut command = Command::new(BIN);
        command.arg("crawl").args(args);
        let quiet = command.stdout(Stdio::piped()).stderr(Stdio::piped());
        Self(quiet.spawn().unwrap())
    }

    /// This process and its workers.
    fn pids(&self) -> Vec<u32> {
        let me = self.0.id();
        let child = |pid: &u32| stat(*pid).is_some_and(|(_, parent)| parent == me);
        let all = std::fs::read_dir("/proc").unwrap();
        let workers = all.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
        [me].into_iter().chain(workers.filter(child)).collect()
    }

    fn end(mut self) -> Output {
        let began = Instant::now();
        while self.0.try_wait().unwrap().is_none() {
            assert!(began.elapsed() < LIMIT, "the crawl did not finish");
            std::thread::sleep(ms(10));
        }
        let read = |pipe: Option<&mut dyn Read>| {
            let mut all = Vec::new();
            pipe.unwrap().read_to_end(&mut all).unwrap();
            all
        };
        let stdout = read(self.0.stdout.as_mut().map(|p| p as &mut dyn Read));
        let stderr = read(self.0.stderr.as_mut().map(|p| p as &mut dyn Read));
        let status = self.0.wait().unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

/// (state, parent) of a process.
fn stat(pid: u32) -> Option<(char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some((fields.next()?.chars().next()?, fields.next()?.parse().ok()?))
}

/// `kill -9` for all of them at once, as when the machine goes down, until they are gone.
fn kill(pids: &[u32]) {
    for &pid in pids {
        // SAFETY: kill only sends a signal, to a process this test started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    wait_gone(pids);
}

fn wait_gone(pids: &[u32]) {
    let began = Instant::now();
    while !pids.iter().all(|&p| stat(p).is_none_or(|(s, _)| s == 'Z')) {
        assert!(began.elapsed() < LIMIT, "still running");
        std::thread::sleep(ms(5));
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < LIMIT, "never happened: {what}");
        std::thread::sleep(ms(2));
    }
}

/// Who is killed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kill {
    Everyone,
    OneWorker,
    Coordinator,
}

/// Crawls `web` with the real program, killing it after 20, 70 and 120 page requests and
/// resuming it at once, and checks everything it leaves.
fn killed_and_resumed(workers: &str, who: Kill) {
    let name = format!("kill-{workers}-{who:?}");
    let (sites, out) = (web(), out_dir(&name));
    let (seeds, run) = (out.join("seeds.txt"), out.join("run"));
    std::fs::write(&seeds, sites.url(0, "/p/0").as_str()).unwrap();
    let run = run.to_str().unwrap();
    let mut crawl = Running::start(&[
        "--seeds",
        seeds.to_str().unwrap(),
        "--contact",
        "https://example.com/bot",
        "--out",
        run,
        "--min-delay-ms",
        "100",
        "--save-every-ms",
        "50",
        "--workers",
        workers,
        "--breadth-first",
    ]);
    for after in [20, 70, 120] {
        until("enough pages", || sites.pages() >= after);
        let pids = crawl.pids();
        assert_eq!(pids.len(), if workers == "1" { 1 } else { 4 });
        match who {
            Kill::Everyone => kill(&pids),
            Kill::OneWorker => {
                kill(&pids[1..2]);
                let o = crawl.end();
                let err = String::from_utf8(o.stderr).unwrap();
                assert!(err.contains("crashed"), "{err}");
                assert_eq!(o.status.code(), Some(1));
            }
            Kill::Coordinator => {
                kill(&pids[..1]);
                wait_gone(&pids);
            }
        }
        crawl = Running::start(&["--resume", run]);
    }
    let o = crawl.end();
    let (said, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    assert!(o.status.success(), "{name}: {said}{err}");
    assert!(
        said.contains("done") && err.contains("carrying on"),
        "{said}{err}"
    );

    let run = Path::new(run);
    let (want_rows, want_pages) = expected(&sites);
    let rows = rows(run);
    assert_eq!(urls(&rows), want_rows, "{name}: rows missing or doubled");
    assert_eq!(archived(run), want_pages, "{name}: the archive");
    assert_tidy(run);
    sites.assert_polite(ms(100));
    // Only what came after the last save is fetched twice: a page or two per site and kill.
    let twice = sites.pages() - rows.len();
    assert!(
        twice <= 3 * 2 * SITES,
        "{name}: {twice} pages fetched again"
    );

    let report = json(&run.join("report.json"));
    assert_eq!(report["store"]["records"], rows.len());
    assert_eq!(report["store"]["warc_records"], want_pages.len());
    assert_eq!(report["pages"], rows.len());
    let status: BTreeMap<String, u64> = serde_json::from_value(report["status"].clone()).unwrap();
    let want = [
        ("200", SITES * PAGES),
        ("301", 2 * SITES),
        ("404", 2 * SITES),
    ];
    assert_eq!(status, want.map(|(s, n)| (s.to_owned(), n as u64)).into());
    assert_eq!(report["frontier"]["queued"], 0);
    assert_eq!(report["frontier"]["dropped_disallowed"], SITES * PAGES);
    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn a_crawl_killed_three_times_has_every_page_exactly_once() {
    killed_and_resumed("1", Kill::Everyone);
}

#[test]
fn so_does_a_split_crawl_whoever_is_killed() {
    for who in [Kill::Everyone, Kill::OneWorker, Kill::Coordinator] {
        killed_and_resumed("3", who);
    }
}

/// The saves of a split crawl only fit together if they are from the same moment: a link that
/// one worker has sent must be one that the other has received. So when one dies, the others
/// don't save what they did since the last save all of them made.
#[test]
fn workers_left_by_a_crash_keep_the_saves_they_made_together() {
    let (sites, dir) = (web(), out_dir("together"));
    let (seeds, out) = (dir.join("seeds.txt"), dir.join("run"));
    std::fs::write(&seeds, sites.url(0, "/p/0").as_str()).unwrap();
    let mut args = vec!["--seeds", seeds.to_str().unwrap(), "--out"];
    args.extend([out.to_str().unwrap(), "--contact", "a@example.com"]);
    // The first save, at the start, is the only one.
    args.extend(["--min-delay-ms", "50", "--workers", "3", "--breadth-first"]);
    let spent = || -> Vec<u64> {
        let save = |i| json(&out.join(format!("worker-{i}/checkpoint.json")));
        let spent = |i| save(i)["state"]["spent"].as_u64().unwrap();
        (0..3).map(spent).collect()
    };
    let mut crawl = Running::start(&args);
    for (after, whole) in [(40, false), (80, true)] {
        until("enough pages", || sites.pages() >= after);
        let pids = crawl.pids();
        kill(if whole { &pids[..1] } else { &pids[2..3] });
        wait_gone(&pids);
        assert_eq!(spent(), [0, 0, 0]);
        crawl = Running::start(&["--resume", out.to_str().unwrap()]);
    }
    // Ctrl-C is different: they save once nothing is on its way between them any more.
    until("enough pages", || sites.pages() >= 120);
    // SAFETY: kill only sends a signal, to a process this test started.
    assert_eq!(unsafe { libc::kill(crawl.0.id() as i32, libc::SIGINT) }, 0);
    assert!(crawl.end().status.success());
    let saved = spent();
    assert!(saved.iter().all(|&n| n > 0), "{saved:?}");
    assert_eq!(saved.iter().sum::<u64>() as usize, rows(&out).len());
    let o = Running::start(&["--resume", out.to_str().unwrap()]).end();
    assert!(o.status.success());
    assert_eq!(urls(&rows(&out)), expected(&sites).0);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- in this process, stopped ----------

/// Crawls until the sites have had `stop_after` page requests, or to the end.
async fn crawl(
    cfg: CrawlConfig,
    workers: usize,
    sites: &Sites,
    stop_after: usize,
) -> Result<Report, BoxError> {
    let stop = async {
        while sites.pages() < stop_after {
            tokio::time::sleep(ms(2)).await;
        }
    };
    let whole = async {
        match workers {
            1 => crawler::run(cfg, stop).await,
            n => workers::run(cfg, n, Path::new(BIN), stop).await,
        }
    };
    let done = tokio::time::timeout(LIMIT, whole).await;
    done.expect("the crawl did not finish")
}

fn config(seed: Url, out: &Path) -> CrawlConfig {
    CrawlConfig {
        concurrency: 32,
        min_delay: ms(10),
        delay_factor: 0.0,
        user_agent: "McCrawl/0.1 (+test)".into(),
        robots_retry: ms(50),
        ..CrawlConfig::new(vec![seed], out.to_path_buf())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_crawl_carries_on_and_fetches_nothing_twice() {
    for n in [1, 3] {
        let (sites, dir) = (web(), out_dir(&format!("stop-{n}")));
        let mut out = dir.join("run");
        let mut cfg = config(sites.url(0, "/p/0"), &out);
        let (mut before, began) = (0.0, Instant::now());
        for (i, stop_after) in [5, 60, 130].into_iter().enumerate() {
            let r = crawl(cfg, n, &sites, stop_after).await.unwrap();
            assert_eq!(r.pages as usize, rows(&out).len());
            assert!(r.frontier.queued > 0 && out.join("report.json").exists());
            // The report is about all the runs so far.
            assert!(r.wall_secs > before, "{} after {before}", r.wall_secs);
            before = r.wall_secs;
            // It doesn't matter where the directory is now.
            let moved = dir.join(format!("moved-{i}"));
            std::fs::rename(&out, &moved).unwrap();
            out = moved;
            let saved = checkpoint::resume(&out).unwrap();
            assert_eq!((saved.1, &saved.0.out_dir), (n, &out));
            cfg = saved.0;
        }
        let r = crawl(cfg, n, &sites, usize::MAX).await.unwrap();
        // All four runs, bar starting them and what this test did in between.
        let took = began.elapsed().as_secs_f64();
        assert!(
            (took / 2.0..=took).contains(&r.wall_secs),
            "{} of {took}",
            r.wall_secs
        );
        let (want_rows, want_pages) = expected(&sites);
        let rows = rows(&out);
        assert_eq!(urls(&rows), want_rows);
        assert_eq!(archived(&out), want_pages);
        assert_eq!(sites.pages(), rows.len(), "a page was fetched twice");
        sites.assert_polite(ms(10));
        assert_eq!((r.pages as usize, r.frontier.queued), (rows.len(), 0));
        assert_eq!(r.frontier.hosts, SITES);
        assert_tidy(&out);
        assert!(out.join("report.json").exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fetches_cut_off_by_a_stop_run_again_and_the_budget_covers_all_runs() {
    // Every site's /hang doesn't answer the first time it is asked, and then does.
    let asked = Arc::new(Mutex::new(HashMap::new()));
    let sites = serve(6, move |addrs, i, path| {
        if path == "/robots.txt" {
            return (404, String::new(), Duration::ZERO);
        }
        if path == "/hang" {
            let mut asked = asked.lock().unwrap();
            let times = asked.entry(i).or_insert(0);
            *times += 1;
            let wait = if *times == 1 { ms(3_600_000) } else { ms(1) };
            return (200, format!("slow {i}"), wait);
        }
        let n: usize = path[1..].parse().unwrap();
        let links: String = [n * 2, n * 2 + 1]
            .iter()
            .map(|m| format!("<a href=\"http://{}/{m}\">x</a>", addrs[m % 6]))
            .collect();
        (200, format!("{n} {links}"), ms(1))
    });
    let dir = out_dir("cut-off");
    let out = dir.join("run");
    let cfg = CrawlConfig {
        seeds: (0..6)
            .flat_map(|i| [sites.url(i, "/hang"), sites.url(i, "/1")])
            .collect(),
        grace: ms(100),
        // So low that robots.txt and /hang are all a site gets, unless /hang is given back.
        per_host_cap: 5,
        budget: 25,
        ..config(sites.url(0, "/1"), &out)
    };
    let r = crawl(cfg, 1, &sites, 6).await.unwrap();
    assert_eq!((r.pages, r.store.records), (0, 0), "all six were hanging");
    for stop_after in [15, usize::MAX] {
        let (cfg, _) = checkpoint::resume(&out).unwrap();
        crawl(cfg, 1, &sites, stop_after).await.unwrap();
    }
    let rows = rows(&out);
    let hung = urls(&rows).iter().filter(|u| u.ends_with("/hang")).count();
    assert_eq!((hung, rows.len()), (6, 25));
    let mut each: BTreeMap<String, u32> = BTreeMap::new();
    for row in &rows {
        *each.entry(row["host"].to_string()).or_default() += 1;
    }
    assert!(each.values().all(|&n| n <= 5), "{each:?}");
    let mut unique = urls(&rows);
    unique.dedup();
    assert_eq!(unique.len(), 25);
    std::fs::remove_dir_all(&dir).ok();
}

/// Every file in a directory, with its content.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let files = std::fs::read_dir(dir).unwrap();
    let files = files.map(|f| f.unwrap().path()).filter(|p| p.is_file());
    files
        .map(|p| (p.clone(), std::fs::read(p).unwrap()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cant_be_resumed_is_refused_and_left_alone() {
    let (sites, dir) = (web(), out_dir("refused"));
    let refused = |dir: &Path, why: &str| {
        let e = checkpoint::resume(dir).expect_err(why).to_string();
        assert!(e.contains(why), "{e}");
    };
    refused(&dir, "there is no saved crawl in");
    refused(&dir.join("nowhere"), "there is no saved crawl in");

    // A finished one, small enough to finish.
    let done = dir.join("done");
    let cfg = CrawlConfig {
        budget: 3,
        ..config(sites.url(0, "/p/0"), &done)
    };
    crawl(cfg, 1, &sites, usize::MAX).await.unwrap();
    refused(&done, "has finished: there is nothing to resume");

    // One worker's part.
    let split = dir.join("split");
    let start = sites.pages();
    let cfg = config(sites.url(0, "/p/0"), &split);
    crawl(cfg, 2, &sites, start + 30).await.unwrap();
    refused(&split.join("worker-1"), "is one worker's part of a crawl");
    assert_eq!(checkpoint::resume(&split).unwrap().1, 2);

    // Files that don't fit the save. Each is found before anything is changed.
    let out = dir.join("broken");
    let start = sites.pages();
    let cfg = config(sites.url(0, "/p/0"), &out);
    crawl(cfg, 1, &sites, start + 30).await.unwrap();
    let good = contents(&out);
    let short = |name: &str| good[&out.join(name)][1..].to_vec();
    let broken = [
        ("pages.jsonl", Some(short("pages.jsonl")), "shorter"),
        ("pages.jsonl", None, "pages.jsonl"),
        ("crawl-00000.warc.gz", Some(Vec::new()), "shorter"),
        ("crawl-00000.warc.gz", None, "crawl-00000.warc.gz"),
        ("queue.jsonl", Some(short("queue.jsonl")), "queue.jsonl"),
        ("queue.jsonl", None, "queue.jsonl"),
        ("checkpoint.json", Some(b"{".to_vec()), "unreadable"),
    ];
    for (name, content, why) in broken {
        match content {
            Some(c) => std::fs::write(out.join(name), c).unwrap(),
            None => std::fs::remove_file(out.join(name)).unwrap(),
        }
        let before = contents(&out);
        let e = match checkpoint::resume(&out) {
            Ok((cfg, _)) => crawl(cfg, 1, &sites, usize::MAX).await.unwrap_err(),
            Err(e) => e,
        };
        assert!(e.to_string().contains(why), "{name}: {e}");
        assert_eq!(contents(&out), before, "{name}: something was changed");
        std::fs::write(out.join(name), &good[&out.join(name)]).unwrap();
    }

    // Two at once: the second is refused and the first doesn't notice.
    let (cfg, _) = checkpoint::resume(&out).unwrap();
    let first = crawl(cfg.clone(), 1, &sites, usize::MAX);
    let second = async {
        until_async(|| !out.join("report.json").exists()).await;
        crawl(cfg.clone(), 1, &sites, usize::MAX).await
    };
    let (first, second) = tokio::join!(first, second);
    let e = second.unwrap_err().to_string();
    assert!(e.contains("is in use by another crawl"), "{e}");
    assert_eq!(first.unwrap().pages as usize, rows(&out).len());
    assert_eq!(urls(&rows(&out)), expected(&sites).0);
    std::fs::remove_dir_all(&dir).ok();
}

async fn until_async(done: impl Fn() -> bool) {
    while !done() {
        tokio::time::sleep(ms(1)).await;
    }
}

/// The disk fails under a running crawl: it must say so, not take an unreadable queue for an
/// empty one and end as if it were done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_url_file_that_breaks_ends_the_crawl_with_an_error() {
    // One site, so nothing else is in flight when its next URL can't be read.
    let sites = serve(1, |addrs, _, path| match path {
        "/robots.txt" => (404, String::new(), Duration::ZERO),
        _ => {
            let n: usize = path[1..].parse().unwrap();
            let link = |m| format!("<a href=\"http://{}/{m}\">x</a>", addrs[0]);
            (200, link(n + 1) + &link(n + 1000), ms(1))
        }
    });
    let dir = out_dir("disk");
    let out = dir.join("run");
    let cfg = CrawlConfig {
        save_every: ms(5), // so that the file is written all the time
        ..config(sites.url(0, "/1"), &out)
    };
    let broken = async {
        until_async(|| sites.pages() >= 10).await;
        let mut urls = std::fs::File::options();
        let urls = urls.write(true).open(out.join("queue.jsonl"));
        urls.unwrap().set_len(0).unwrap();
        pending::<()>().await
    };
    let e = tokio::select! {
        r = crawl(cfg, 1, &sites, usize::MAX) => r.unwrap_err().to_string(),
        () = broken => unreachable!(),
    };
    assert!(e.contains("queue.jsonl"), "{e}");
    assert!(!out.join("report.json").exists() && out.join("checkpoint.json").exists());
    std::fs::remove_dir_all(&dir).ok();
}
