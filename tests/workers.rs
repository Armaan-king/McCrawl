//! Crawls split between worker processes: the same pages as one process, each exactly once and
//! only by its site's owner; ended, stopped and crashed in every way that must not hang or
//! leave a process behind. Linux only: the tests find and kill processes through `/proc`.
#![cfg(target_os = "linux")]

use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use mccrawl::crawler::{self, BoxError, CrawlConfig, Order, Worker, run_worker};
use mccrawl::frontier::UrlEntry;
use mccrawl::metrics::{Links, Progress, Report};
use mccrawl::shard::{Mesh, owner};
use mccrawl::workers::{self, Rounds, Verdict};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, pending};
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use url::Url;

const BIN: &str = env!("CARGO_BIN_EXE_mccrawl");
/// No test crawl should take this long; past it, the crawl is reported as hung.
const LIMIT: Duration = Duration::from_secs(30);

fn out_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mccrawl-workers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The rows worker `i` wrote.
fn rows(out: &Path, i: usize) -> Vec<Value> {
    std::fs::read_to_string(out.join(format!("worker-{i}/pages.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

/// A site answering for any host name on any 127.x address, from its own thread, that logs
/// (host, path) for every request.
struct Site {
    addrs: Vec<SocketAddr>,
    log: Arc<Mutex<Vec<(String, String)>>>,
}

impl Site {
    fn requests(&self) -> Vec<(String, String)> {
        self.log.lock().unwrap().clone()
    }

    fn url(&self, host: &str, path: &str) -> Url {
        let port = self.addrs[0].port();
        Url::parse(&format!("http://{host}:{port}{path}")).unwrap()
    }
}

/// `route(addrs, host, path)` gives the status, the body (the target, for a redirect) and how
/// long to wait first. It listens on 127.0.0.1 and up, `ips` addresses, each on its own port.
fn serve(
    ips: u8,
    route: impl Fn(&[SocketAddr], &str, &str) -> (u16, String, Duration) + Send + Sync + 'static,
) -> Site {
    let listeners: Vec<_> = (1..=ips)
        .map(|k| std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, k], 0))).unwrap())
        .collect();
    let addrs: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
    let log = Arc::new(Mutex::new(Vec::new()));
    let state = Arc::new((route, addrs.clone(), log.clone()));
    let app = Router::new().fallback(move |headers: HeaderMap, uri: Uri| {
        let state = state.clone();
        async move {
            let (route, addrs, log) = &*state;
            let host = headers["host"].to_str().unwrap();
            let host = host.split(':').next().unwrap().to_owned();
            let path = uri.path().to_owned();
            let (status, body, wait) = route(addrs, &host, &path);
            log.lock().unwrap().push((host, path));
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
    Site { addrs, log }
}

fn answer(status: u16, body: String) -> Response {
    let code = StatusCode::from_u16(status).unwrap();
    if status == 301 {
        return (code, [(header::LOCATION, body)]).into_response();
    }
    (code, [(header::CONTENT_TYPE, "text/html")], body).into_response()
}

/// Test-sized settings: 5 ms between requests to a host, no adaptive delay.
fn config(seeds: Vec<Url>, out: &Path, hosts: &[String], site: &Site) -> CrawlConfig {
    CrawlConfig {
        concurrency: 32,
        min_delay: Duration::from_millis(5),
        delay_factor: 0.0,
        user_agent: "McCrawl/0.1 (+test)".into(),
        resolve: hosts.iter().map(|h| (h.clone(), site.addrs[0])).collect(),
        robots_retry: Duration::from_millis(50),
        ..CrawlConfig::new(seeds, out.to_path_buf())
    }
}

async fn crawl(
    cfg: CrawlConfig,
    workers: usize,
    stop: impl Future<Output = ()>,
) -> Result<Report, BoxError> {
    tokio::time::timeout(LIMIT, workers::run(cfg, workers, Path::new(BIN), stop))
        .await
        .expect("the crawl did not finish")
}

/// 24 hosts with 20 pages each. Every page links within its host, to two other hosts, and to a
/// redirect that leads to another host.
fn web() -> (Vec<String>, Site) {
    let hosts: Vec<String> = (0..24).map(|i| format!("s{i}.test")).collect();
    let site = serve(1, |addrs, host, path| {
        let port = addrs[0].port();
        let i: usize = host[1..].trim_end_matches(".test").parse().unwrap();
        let Some((kind, n)) = path[1..].split_once('/') else {
            return (404, String::new(), Duration::ZERO); // robots.txt
        };
        let n: usize = n.parse().unwrap();
        let to = |h: usize, kind: &str, n: usize| {
            format!("http://s{}.test:{port}/{kind}/{}", h % 24, n % 20)
        };
        if kind == "r" {
            return (301, to(i * 3 + n, "p", n + 1), Duration::ZERO);
        }
        let links = [
            to(i, "p", n + 1),
            to(i, "p", n * 7 + 3),
            to(i * 5 + n, "p", n),
            to(i + 1, "p", n + 2),
            to(i + n, "r", n),
        ];
        let body: String = links
            .iter()
            .map(|l| format!("<a href=\"{l}\">x</a>"))
            .collect();
        (
            200,
            format!("page {n} of {host} {body}"),
            Duration::from_millis(2),
        )
    });
    (hosts, site)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_number_of_workers_fetches_every_page_exactly_once() {
    let mut first: Option<BTreeSet<(String, String)>> = None;
    for n in [1, 2, 4] {
        let (hosts, site) = web();
        let out = out_dir(&format!("once-{n}"));
        let cfg = config(vec![site.url("s0.test", "/p/0")], &out, &hosts, &site);
        let r = if n == 1 {
            crawler::run(cfg, pending()).await.unwrap()
        } else {
            crawl(cfg, n, pending()).await.unwrap()
        };
        // The server's side: robots.txt once per host, and no page twice, whoever asked.
        let mut requests = site.requests();
        let total = requests.len();
        requests.sort();
        requests.dedup();
        assert_eq!(total, requests.len(), "{n} workers: a page fetched twice");
        assert_eq!(total as u64, r.pages + r.robots_fetches);
        assert_eq!((r.robots_fetches, r.frontier.hosts), (24, 24));
        assert_eq!((r.frontier.queued, r.errors.len()), (0, 0));
        let set: BTreeSet<_> = requests.into_iter().collect();
        assert!(set.len() > 24 * 20, "{}", set.len());
        let first = first.get_or_insert_with(|| set.clone());
        assert_eq!(&set, first, "{n} workers: other pages than one process");
        if n == 1 {
            std::fs::remove_dir_all(&out).ok();
            continue;
        }
        // Each worker fetched from its own sites only, and the combined report adds them up.
        let mut sum = BTreeMap::new();
        for i in 0..n {
            let rows = rows(&out, i);
            assert!(!rows.is_empty(), "worker {i} of {n} did nothing");
            for row in &rows {
                assert_eq!(owner(text(row, "host"), n), i, "{}", row["url"]);
            }
            let part = json(&out.join(format!("worker-{i}/report.json")));
            assert_eq!(part["store"]["records"], rows.len());
            assert_eq!(
                (&part["config"]["worker"], &part["config"]["workers"]),
                (&i.into(), &n.into())
            );
            // No rendering, no browser.
            assert_eq!(part["config"]["render"], 0);
            for key in ["pages", "bytes", "redirects", "robots_fetches"] {
                *sum.entry(key).or_insert(0) += part[key].as_u64().unwrap();
            }
        }
        let whole = json(&out.join("report.json"));
        for (key, n) in sum {
            assert_eq!(whole[key], n, "{key}");
        }
        assert_eq!(whole["pages"], r.pages);
        assert_eq!(r.store.warc_files as usize, n);
        assert_eq!(
            (&whole["config"]["worker"], &whole["config"]["workers"]),
            (&Value::Null, &n.into())
        );
        assert!(!out.join("pages.jsonl").exists());
        std::fs::remove_dir_all(&out).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_slots_and_rate_are_shared_out_evenly() {
    let (hosts, site) = web();
    let out = out_dir("shares");
    let seeds = hosts.iter().map(|h| site.url(h, "/p/0")).collect();
    let cfg = CrawlConfig {
        budget: 102,
        concurrency: 11,
        max_rate: Some(400.0),
        render: 3,
        ..config(seeds, &out, &hosts, &site)
    };
    let r = crawl(cfg, 4, pending()).await.unwrap();
    assert_eq!(r.pages, 102, "the budget is exact");
    let part = |key: &str| {
        (0..4)
            .map(|i| json(&out.join(format!("worker-{i}/report.json")))["config"][key].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(part("budget"), [26, 26, 25, 25]);
    assert_eq!(part("concurrency"), [3, 3, 3, 2]);
    assert_eq!(part("max_rate"), [100.0; 4]);
    // A browser each, with at least one tab.
    assert_eq!(part("render"), [1; 4]);
    let whole = json(&out.join("report.json"));
    assert_eq!(
        (&whole["config"]["budget"], &whole["config"]["concurrency"]),
        (&102.into(), &11.into())
    );
    assert_eq!(whole["config"]["render"], 3);
    std::fs::remove_dir_all(&out).ok();
}

/// An endless web: page `n` of every host links to three pages of other hosts. `/hang` never
/// answers.
fn endless() -> (Vec<String>, Site) {
    let hosts: Vec<String> = (0..24).map(|i| format!("s{i}.test")).collect();
    let site = serve(1, |addrs, host, path| {
        let port = addrs[0].port();
        if path == "/hang" {
            return (200, String::new(), Duration::from_secs(3600));
        }
        let Some(n) = path.strip_prefix("/p/") else {
            return (404, String::new(), Duration::ZERO);
        };
        let n: u64 = n.parse().unwrap();
        let i: u64 = host[1..].trim_end_matches(".test").parse().unwrap();
        let link = |k: u64| {
            let h = (i + k) % 24;
            format!(
                "<a href=\"http://s{h}.test:{port}/p/{}\">x</a>",
                n * 3 + k + i
            )
        };
        let body = format!("{}{}{}", link(1), link(5), link(11));
        (200, body, Duration::from_millis(5))
    });
    (hosts, site)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_ends_every_worker_and_loses_no_link() {
    let (hosts, site) = endless();
    let out = out_dir("stop");
    let seeds: Vec<Url> = hosts.iter().map(|h| site.url(h, "/p/1")).collect();
    let (tx, mut rx) = watch::channel(Progress::default());
    let watcher = tokio::spawn(async move {
        let mut seen = Vec::new();
        while rx.changed().await.is_ok() {
            seen.push(rx.borrow_and_update().clone());
        }
        seen
    });
    let cfg = CrawlConfig {
        progress: Some(tx),
        ..config(seeds.clone(), &out, &hosts, &site)
    };
    let t = Instant::now();
    let stop = tokio::time::sleep(Duration::from_millis(1500));
    let r = crawl(cfg, 3, stop).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    let sent = site.requests().len();
    assert_eq!(sent as u64, r.pages + r.robots_fetches);
    assert!(r.pages > 100, "{}", r.pages);
    // Every link found is either fetched or still queued, the ones that were on their way
    // between workers at the stop included.
    let mut known: BTreeSet<String> = seeds.iter().map(Url::to_string).collect();
    let mut fetched = 0;
    for i in 0..3 {
        for row in rows(&out, i) {
            fetched += 1;
            let links = row["links"].as_array().unwrap();
            known.extend(links.iter().map(|l| text(l, "url").to_owned()));
        }
    }
    assert_eq!(fetched, r.pages);
    assert_eq!(known.len() as u64, fetched + r.frontier.queued as u64);
    // The dashboard saw the whole crawl, then that it was stopping.
    let seen = watcher.await.unwrap();
    let last = seen.last().unwrap();
    assert_eq!((last.pages, last.saving), (r.pages, true));
    assert!(last.stopping && !seen[2].stopping);
    assert!(seen.iter().any(|p| p.in_flight > 0 && p.cpu_secs.is_some()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(site.requests().len(), sent, "requests after the end");
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_grace_period_ends_a_worker_with_a_hung_fetch() {
    let (hosts, site) = endless();
    let out = out_dir("hang");
    let cfg = CrawlConfig {
        grace: Duration::from_millis(700),
        ..config(vec![site.url("s0.test", "/hang")], &out, &hosts, &site)
    };
    let t = Instant::now();
    let stop = tokio::time::sleep(Duration::from_millis(800));
    let r = crawl(cfg, 3, stop).await.unwrap();
    let took = t.elapsed();
    assert!(
        took > Duration::from_millis(1500) && took < Duration::from_secs(4),
        "{took:?}"
    );
    assert_eq!((r.pages, r.robots_fetches), (0, 1));
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_settings_and_earlier_output_are_refused_before_anything_starts() {
    let (hosts, site) = endless();
    let out = out_dir("refuse");
    let cfg = config(vec![site.url("s0.test", "/p/1")], &out, &hosts, &site);
    let refuse = async |cfg: CrawlConfig, n| crawl(cfg, n, pending()).await.unwrap_err();
    let few = CrawlConfig {
        concurrency: 3,
        ..cfg.clone()
    };
    let e = refuse(few, 4).await.to_string();
    assert_eq!(e, "4 workers need at least 4 slots; there are 3");
    let slow = CrawlConfig {
        max_rate: Some(0.003),
        ..cfg.clone()
    };
    let e = refuse(slow, 4).await.to_string();
    assert!(
        e.starts_with("split between 4 workers: max_rate must be"),
        "{e}"
    );
    let bad = CrawlConfig {
        delay_factor: -1.0,
        ..cfg.clone()
    };
    let e = refuse(bad, 2).await.to_string();
    assert!(e.starts_with("delay_factor must be"), "{e}");
    assert!(
        refuse(cfg.clone(), 0)
            .await
            .to_string()
            .contains("1 worker")
    );
    assert!(!out.exists() && site.requests().is_empty());
    // An earlier crawl, by one process or several.
    for name in ["pages.jsonl", "report.json", "worker-0/pages.jsonl"] {
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(out.join(name).parent().unwrap()).unwrap();
        std::fs::write(out.join(name), "keep").unwrap();
        let e = refuse(cfg.clone(), 2).await;
        let io = e.downcast_ref::<std::io::Error>().expect("an io::Error");
        assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(out.join(name)).unwrap(), b"keep");
    }
    // And one process doesn't write among several workers' output either.
    let e = crawler::run(cfg.clone(), pending()).await.unwrap_err();
    let io = e.downcast_ref::<std::io::Error>().expect("an io::Error");
    assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(!out.join("pages.jsonl").exists() && site.requests().is_empty());

    // A program that isn't McCrawl, or isn't there.
    let _ = std::fs::remove_dir_all(&out);
    let e = workers::run(cfg.clone(), 2, Path::new("/bin/false"), pending()).await;
    let e = e.unwrap_err().to_string();
    assert!(e.contains("worker 0") || e.contains("worker 1"), "{e}");
    let e = workers::run(cfg, 2, Path::new("/nonexistent"), pending()).await;
    let e = e.unwrap_err().to_string();
    assert!(e.starts_with("can't start worker 0: "), "{e}");
    assert!(!out.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_fails_stops_the_others_and_is_named() {
    let (hosts, site) = endless();
    let out = out_dir("fails");
    // Worker 1 can't create its output.
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("worker-1"), "a file").unwrap();
    let seeds = hosts.iter().map(|h| site.url(h, "/p/1")).collect();
    let t = Instant::now();
    let e = crawl(config(seeds, &out, &hosts, &site), 3, pending()).await;
    let e = e.unwrap_err().to_string();
    assert!(
        e.starts_with("worker 1 failed: ") && e.ends_with(", so the crawl was stopped"),
        "{e}"
    );
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(!out.join("report.json").exists());
    for i in [0, 2] {
        assert!(out.join(format!("worker-{i}/report.json")).exists());
    }
    std::fs::remove_dir_all(&out).ok();
}

// ---------- telling when it's over ----------

#[test]
fn the_crawl_is_over_only_after_two_quiet_rounds_with_nothing_sent_between() {
    let mut rounds = Rounds::default();
    let at = |poll, idle, sent, received| Links {
        idle,
        sent,
        received,
        poll,
    };
    // Round 1: the first answer, then both. One is busy, so the next round waits for a tick.
    assert_eq!(rounds.next(&[at(0, false, 0, 0); 2]), Some(1));
    let one = [at(1, true, 0, 0), at(0, false, 0, 0)];
    assert_eq!(
        (rounds.next(&one), rounds.judge(&one)),
        (None, Verdict::Wait)
    );
    let both = [at(1, true, 0, 0), at(1, false, 0, 0)];
    assert_eq!(rounds.judge(&both), Verdict::Wait);
    assert_eq!(rounds.next(&both), Some(2));
    // All idle, but a URL is on its way.
    let flying = [at(2, true, 3, 0), at(2, true, 0, 2)];
    assert_eq!(rounds.judge(&flying), Verdict::Wait);
    assert_eq!(rounds.next(&flying), Some(3));
    // The trap. A says idle; then B sends it a URL, and A sends one back; then B says idle,
    // having sent 1 and received 1. The totals agree although A is at work.
    let trap = [at(3, true, 0, 0), at(3, true, 1, 1)];
    assert_eq!(rounds.judge(&trap), Verdict::Ask(4));
    let seen = [at(4, false, 1, 1), at(4, true, 1, 1)];
    assert_eq!(rounds.judge(&seen), Verdict::Wait);
    assert_eq!(rounds.next(&seen), Some(5));
    // Quiet twice, but something happened in between: ask once more.
    assert_eq!(rounds.judge(&[at(5, true, 1, 1); 2]), Verdict::Ask(6));
    assert_eq!(rounds.judge(&[at(6, true, 2, 2); 2]), Verdict::Ask(7));
    // An old answer next to a new one settles nothing.
    let late = [at(7, true, 2, 2), at(6, true, 2, 2)];
    assert_eq!(rounds.judge(&late), Verdict::Wait);
    assert_eq!(rounds.judge(&[at(7, true, 2, 2); 2]), Verdict::Over);
    // Quiet, busy, quiet isn't two quiet rounds in a row.
    let mut rounds = Rounds::default();
    rounds.next(&[at(0, false, 0, 0)]);
    assert_eq!(rounds.judge(&[at(1, true, 0, 0)]), Verdict::Ask(2));
    assert_eq!(rounds.judge(&[at(2, false, 0, 0)]), Verdict::Wait);
    rounds.next(&[at(2, false, 0, 0)]);
    assert_eq!(rounds.judge(&[at(3, true, 0, 0)]), Verdict::Ask(4));
    assert_eq!(rounds.judge(&[at(4, true, 0, 0)]), Verdict::Over);
}

// ---------- one worker, with the test as its coordinator ----------

async fn poll(orders: &mpsc::UnboundedSender<Order>, rx: &mut watch::Receiver<Progress>) -> Links {
    let n = rx.borrow().links.poll + 1;
    orders.send(Order::Poll(n)).unwrap();
    let answer = rx.wait_for(|p| p.links.poll == n);
    let answer = tokio::time::timeout(Duration::from_secs(5), answer).await;
    answer.expect("no answer to a poll").unwrap().links
}

/// Two connected workers on `"t"`.
async fn pair() -> [Mesh; 2] {
    let a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addrs = [a.local_addr().unwrap(), b.local_addr().unwrap()];
    [
        Mesh::connect(a, 0, &addrs, "t").await.unwrap(),
        Mesh::connect(b, 1, &addrs, "t").await.unwrap(),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_worker_waits_for_urls_until_told_to_finish() {
    let (hosts, site) = endless();
    let out = out_dir("idle");
    let find = |i| hosts.iter().find(|h| owner(h, 2) == i).unwrap();
    let (mine, theirs) = (find(0), find(1));
    // Both seeds are given to both workers; each takes its own.
    let seeds = vec![site.url(mine, "/robots.txt"), site.url(theirs, "/p/1")];
    let [mesh, mut other] = pair().await;
    let (orders_tx, orders) = mpsc::unbounded_channel();
    let (tx, mut rx) = watch::channel(Progress::default());
    let cfg = CrawlConfig {
        progress: Some(tx),
        budget: 3,
        ..config(seeds, &out, &hosts, &site)
    };
    let crawl = tokio::spawn(run_worker(cfg, Worker { mesh, orders }));

    // Idle, with everything sent to it received.
    let settle = async |rx: &mut _, received| {
        loop {
            let links = poll(&orders_tx, rx).await;
            if links.idle && links.received == received {
                return links;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    // Its one seed is a dead end, so it soon is idle, and stays.
    assert_eq!(settle(&mut rx, 0).await.sent, 0);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!crawl.is_finished());
    assert!(site.requests().iter().all(|(h, _)| h == mine));

    // URLs from the other worker wake it up; what it finds goes back. The last one is over its
    // budget, so it is kept but not fetched.
    let sent = ["/p/1", "/p/2", "/p/1", "/p/7"].map(|p| UrlEntry::seed(site.url(mine, p)));
    assert!(other.route(sent.to_vec()).is_empty());
    assert!(settle(&mut rx, 4).await.sent > 0);
    let p = rx.borrow().clone();
    assert_eq!(p.pages, 3);
    assert!(p.frontier.queued >= 1);

    // Told to finish while the other end is gone: that is how the last crawl steps go.
    drop(other);
    orders_tx.send(Order::Finish).unwrap();
    let totals = tokio::time::timeout(Duration::from_secs(5), crawl).await;
    let totals = totals.expect("didn't finish").unwrap().unwrap();
    assert_eq!(totals.tally.pages, 3);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_loses_another_stops_and_says_so() {
    let (hosts, site) = endless();
    let out = out_dir("lost");
    let [mesh, other] = pair().await;
    drop(other); // the other worker dies
    let (_orders, orders) = mpsc::unbounded_channel();
    let seeds = hosts.iter().map(|h| site.url(h, "/p/1")).collect();
    let cfg = config(seeds, &out, &hosts, &site);
    let end = run_worker(cfg, Worker { mesh, orders });
    let end = tokio::time::timeout(LIMIT, end).await.expect("hung");
    let e = end.unwrap_err().to_string();
    assert!(e.starts_with("lost the connection to worker 1: "), "{e}");
    assert!(out.join("report.json").exists(), "its output is complete");
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_worker_serves_the_others_until_told_to_finish() {
    // Its pages take 300, 400 … 900 ms, and link to the other worker's sites; one never ends.
    let hosts: Vec<String> = (0..40).map(|i| format!("s{i}.test")).collect();
    let (mine, theirs): (Vec<_>, Vec<_>) = hosts.iter().cloned().partition(|h| owner(h, 2) == 0);
    let far = theirs[0].clone();
    let site = serve(1, move |addrs, _, path| {
        let Some(ms) = path.strip_prefix("/wait/") else {
            return (404, String::new(), Duration::ZERO);
        };
        let link = format!("<a href=\"http://{far}:{}{path}\">x</a>", addrs[0].port());
        (200, link, Duration::from_millis(ms.parse().unwrap()))
    });
    let seeds: Vec<Url> = (3..10)
        .map(|i| site.url(&mine[i], &format!("/wait/{i}00")))
        .chain([site.url(&mine[0], "/wait/3600000")])
        .collect();
    for lost in [false, true] {
        let out = out_dir(&format!("serves-{lost}"));
        let [mesh, mut other] = pair().await;
        let (orders_tx, orders) = mpsc::unbounded_channel();
        let (tx, mut rx) = watch::channel(Progress::default());
        let cfg = CrawlConfig {
            progress: Some(tx),
            grace: Duration::from_millis(1500),
            ..config(seeds.clone(), &out, &hosts, &site)
        };
        let pages = || {
            site.requests()
                .iter()
                .filter(|r| r.1 != "/robots.txt")
                .count()
        };
        let before = pages();
        let crawl = tokio::spawn(run_worker(cfg, Worker { mesh, orders }));
        let began = Instant::now();
        while pages() < before + seeds.len() {
            assert!(began.elapsed() < LIMIT, "the pages were never asked for");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        orders_tx.send(Order::Stop).unwrap();
        if lost {
            // Over, and the other one leaves first: its links can't be delivered, and that's no
            // failure any more.
            orders_tx.send(Order::Finish).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(other);
        } else {
            // The fetches in flight finish, except the one that never does, which is abandoned
            // after the grace period. Then it is idle, and stays to take URLs.
            assert!(!poll(&orders_tx, &mut rx).await.idle);
            tokio::time::sleep(Duration::from_millis(1700)).await;
            let links = poll(&orders_tx, &mut rx).await;
            assert_eq!((links.idle, links.sent), (true, 7));
            other.route(vec![UrlEntry::seed(site.url(&mine[1], "/wait/1"))]);
            while poll(&orders_tx, &mut rx).await.received == 0 {}
            assert!(!crawl.is_finished());
            orders_tx.send(Order::Finish).unwrap();
        }
        let totals = tokio::time::timeout(Duration::from_secs(5), crawl).await;
        let totals = totals.expect("didn't finish").unwrap().unwrap();
        assert_eq!(totals.tally.pages, 7);
        assert_eq!(totals.frontier.queued, usize::from(!lost));
        std::fs::remove_dir_all(&out).ok();
    }
}

// ---------- the program, killed in different ways ----------

/// A started crawl, killed when dropped. Its workers then stop by themselves.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the pages of `start` do.
#[derive(Clone, Copy, PartialEq)]
enum Pages {
    /// Endless links between all the sites.
    Linked,
    /// Endless links within each site.
    Apart,
    /// Never answer.
    Hang,
}

/// `mccrawl crawl --workers 3` of 12 loopback addresses, so that every worker has sites. It is
/// in a process group of its own, like a command typed in a terminal.
fn start(out: &Path, pages: Pages) -> (Running, Site, Vec<u32>) {
    let site = serve(12, move |addrs, host, path| {
        if path == "/robots.txt" {
            return (404, String::new(), Duration::ZERO);
        }
        if pages == Pages::Hang {
            return (200, String::new(), Duration::from_secs(3600));
        }
        let n: usize = path[1..].parse().unwrap();
        let links: String = [n + 1, n * 5 + 1]
            .iter()
            .map(|m| {
                let own = addrs.iter().find(|a| a.ip().to_string() == host);
                let to = own.filter(|_| pages == Pages::Apart);
                let to = to.unwrap_or(&addrs[m % 12]);
                format!("<a href=\"http://{to}/{m}\">x</a>")
            })
            .collect();
        (200, links, Duration::from_millis(10))
    });
    std::fs::create_dir_all(out).unwrap();
    let seeds: String = site
        .addrs
        .iter()
        .map(|a| format!("http://{a}/1\n"))
        .collect();
    std::fs::write(out.join("seeds.txt"), seeds).unwrap();
    let child = Command::new(BIN)
        .args([
            "crawl",
            "--workers",
            "3",
            "--min-delay-ms",
            "5",
            "--breadth-first",
        ])
        .args(["--contact", "https://example.com/bot", "--seeds"])
        .arg(out.join("seeds.txt"))
        .arg("--out")
        .arg(out.join("run"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let running = Running(child);
    // Crawling, all three of them.
    let began = Instant::now();
    while site
        .requests()
        .iter()
        .filter(|r| r.1 != "/robots.txt")
        .count()
        < 12
    {
        assert!(began.elapsed() < LIMIT, "the crawl never got going");
        std::thread::sleep(Duration::from_millis(20));
    }
    let workers = children(running.0.id());
    assert_eq!(workers.len(), 3, "{workers:?}");
    (running, site, workers)
}

/// The processes started by `parent`, oldest first.
fn children(parent: u32) -> Vec<u32> {
    let mut found: Vec<u32> = std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&pid: &u32| stat(pid).is_some_and(|(_, ppid)| ppid == parent))
        .collect();
    found.sort();
    found
}

/// (state, parent) of a process.
fn stat(pid: u32) -> Option<(char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some((fields.next()?.chars().next()?, fields.next()?.parse().ok()?))
}

/// Waits until none of `pids` runs (a zombie has ended).
fn gone(pids: &[u32], limit: Duration) -> bool {
    let start = Instant::now();
    while !pids.iter().all(|&p| stat(p).is_none_or(|(s, _)| s == 'Z')) {
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn signal(pid: u32, sig: i32) {
    // SAFETY: kill only sends a signal, to a process this test started.
    assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0);
}

/// Ctrl-C in a terminal: SIGINT for the whole process group.
fn ctrl_c(leader: u32) {
    // SAFETY: as above, to the group `start` made.
    assert_eq!(unsafe { libc::kill(-(leader as i32), libc::SIGINT) }, 0);
}

/// The exit code and stderr, once it has ended.
fn end(mut running: Running, limit: Duration) -> (Option<i32>, String) {
    let start = Instant::now();
    let status = loop {
        if let Some(status) = running.0.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < limit, "still running");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    let mut pipe = running.0.stderr.take().unwrap();
    pipe.read_to_string(&mut err).unwrap();
    (status.code(), err)
}

#[test]
fn killing_a_worker_stops_the_crawl_and_names_it() {
    let out = out_dir("crash");
    let (running, site, workers) = start(&out, Pages::Linked);
    signal(workers[1], libc::SIGKILL);
    let (code, err) = end(running, Duration::from_secs(5));
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("error: worker 1 crashed (signal: 9 (SIGKILL)), so the crawl was stopped"),
        "{err}"
    );
    assert!(gone(&workers, Duration::ZERO), "workers left running");
    let run = out.join("run");
    for i in [0, 2] {
        // The survivors finished properly.
        let report = json(&run.join(format!("worker-{i}/report.json")));
        assert_eq!(report["store"]["records"], rows(&run, i).len());
    }
    assert!(!run.join("worker-1/report.json").exists());
    assert!(!run.join("report.json").exists());
    let sent = site.requests().len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(site.requests().len(), sent, "requests after the end");
    std::fs::remove_dir_all(&out).ok();

    // The others lose their connection to it. Even if they are heard first (the coordinator is
    // held up meanwhile), the crash is named, not what followed from it.
    let (running, _site, workers) = start(&out, Pages::Linked);
    signal(running.0.id(), libc::SIGSTOP);
    signal(workers[1], libc::SIGKILL);
    assert!(gone(&workers, Duration::from_secs(5)), "left running");
    signal(running.0.id(), libc::SIGCONT);
    let (code, err) = end(running, Duration::from_secs(5));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("error: worker 1 crashed (signal: 9"), "{err}");
    std::fs::remove_dir_all(&out).ok();

    // Workers that have nothing to say to each other notice nothing: they are told.
    let (running, _site, workers) = start(&out, Pages::Apart);
    signal(workers[2], libc::SIGKILL);
    let (code, err) = end(running, Duration::from_secs(5));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("error: worker 2 crashed (signal: 9"), "{err}");
    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn workers_stop_by_themselves_if_the_coordinator_is_killed() {
    let out = out_dir("orphans");
    let (running, _site, workers) = start(&out, Pages::Linked);
    signal(running.0.id(), libc::SIGKILL);
    assert!(gone(&workers, Duration::from_secs(5)), "left running");
    for i in 0..3 {
        assert!(out.join(format!("run/worker-{i}/report.json")).exists());
    }
    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn ctrl_c_stops_a_split_crawl_and_a_second_one_quits_at_once() {
    let out = out_dir("ctrl-c");
    let (running, _site, workers) = start(&out, Pages::Linked);
    ctrl_c(running.0.id());
    let (code, err) = end(running, Duration::from_secs(5));
    assert_eq!(code, Some(0), "{err}");
    assert!(out.join("run/report.json").exists());
    assert!(gone(&workers, Duration::ZERO), "workers left running");
    std::fs::remove_dir_all(&out).ok();

    // Fetches that never end: the first waits out the grace period, the second doesn't, and
    // takes the workers with it.
    let (mut running, _site, workers) = start(&out, Pages::Hang);
    ctrl_c(running.0.id());
    std::thread::sleep(Duration::from_millis(600));
    assert!(running.0.try_wait().unwrap().is_none(), "didn't wait");
    let t = Instant::now();
    ctrl_c(running.0.id());
    // Its stderr only ends once the workers, which share it, are gone too.
    let (code, err) = end(running, Duration::from_secs(1));
    assert_eq!(code, Some(130), "{err}");
    assert!(gone(&workers, Duration::ZERO), "left running");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn the_worker_command_is_hidden_and_useless_by_hand() {
    let help = Command::new(BIN).arg("--help").output().unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(!help.contains("worker"), "{help}");
    let o = Command::new(BIN)
        .arg("worker")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8(o.stdout).unwrap();
    assert!(
        said.contains("started by `mccrawl crawl --workers`"),
        "{said}"
    );
}
