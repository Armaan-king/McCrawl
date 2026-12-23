//! Whole crawls: against the mock web, and against small hand-written sites that each test one
//! rule end to end (redirects, retries, robots.txt, nofollow, slots, shutdown, failures).

mod common;

use axum::{
    Router,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri},
    response::IntoResponse,
};
use flate2::read::MultiGzDecoder;
use mccrawl::crawler::{BoxError, CrawlConfig, parse_seeds, run, user_agent};
use mccrawl::metrics::{Progress, Report};
use mccrawl::mockweb::{self, MockConfig};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::pending;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

/// No test crawl should take this long; past it, the crawl is reported as hung.
const LIMIT: Duration = Duration::from_secs(30);

#[test]
fn default_concurrency_is_the_home_network_limit() {
    assert_eq!(
        CrawlConfig::new(Vec::new(), PathBuf::new()).concurrency,
        128
    );
}

/// The settings travel to worker processes as JSON.
#[test]
fn settings_survive_a_trip_through_json() {
    let seeds = parse_seeds("https://example.com/?q=%22\nhttp://b.test:81/ü").0;
    let cfg = CrawlConfig {
        budget: u64::MAX,
        concurrency: 7,
        per_host_cap: 3,
        min_delay: Duration::from_nanos(1_234_567_891),
        delay_factor: 0.1 + 0.2,
        user_agent: "McCrawl/0.1 (+a\"b)".into(),
        robots_agent: "x".into(),
        resolve: vec![("b.test".into(), SocketAddr::from(([127, 0, 0, 1], 81)))],
        max_body: 5,
        robots_retry: Duration::from_millis(50),
        grace: Duration::ZERO,
        warc_rotate_at: 9,
        max_rate: Some(0.3),
        outage_pause: Duration::from_micros(7),
        save_every: Duration::from_millis(250),
        resume: true,
        guesser: Some(PathBuf::from("/g/ü")),
        explore: 0.07,
        render: 3,
        ..CrawlConfig::new(seeds, PathBuf::from("/out put/ü"))
    };
    let back: CrawlConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(format!("{back:?}"), format!("{cfg:?}"));
    // Saved before the guesser, `explore` and `render` existed: breadth-first, nothing at random,
    // nothing rendered, as it was.
    let mut old = serde_json::to_value(&cfg).unwrap();
    for field in ["guesser", "explore", "render"] {
        old.as_object_mut().unwrap().remove(field).unwrap();
    }
    let back: CrawlConfig = serde_json::from_value(old).unwrap();
    assert_eq!((back.guesser, back.explore, back.render), (None, 0.0, 0));
    let new = CrawlConfig::new(Vec::new(), PathBuf::new());
    assert_eq!((new.guesser, new.explore, new.render), (None, 0.0, 0));
}

fn out_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mccrawl-crawler-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Test-sized settings: 5 ms between requests to a host, no adaptive delay, quick robots retries.
fn config(seeds: Vec<Url>, out: &Path, resolve: Vec<(String, SocketAddr)>) -> CrawlConfig {
    CrawlConfig {
        concurrency: 64,
        min_delay: Duration::from_millis(5),
        delay_factor: 0.0,
        user_agent: "McCrawl/0.1 (+test)".into(),
        resolve,
        robots_retry: Duration::from_millis(50),
        ..CrawlConfig::new(seeds, out.to_path_buf())
    }
}

/// A progress channel for a crawl, and a task that collects every snapshot sent on it.
fn progress() -> (watch::Sender<Progress>, JoinHandle<Vec<Progress>>) {
    let (tx, mut rx) = watch::channel(Progress::default());
    let all = tokio::spawn(async move {
        let mut all = Vec::new();
        while rx.changed().await.is_ok() {
            all.push(rx.borrow_and_update().clone());
        }
        all
    });
    (tx, all)
}

/// The snapshots, once `run` has returned. If it kept the sender, this fails instead of hanging.
async fn snapshots(all: JoinHandle<Vec<Progress>>) -> Vec<Progress> {
    tokio::time::timeout(Duration::from_secs(1), all)
        .await
        .expect("the progress channel stayed open after run returned")
        .unwrap()
}

/// `run` with no shutdown signal, failing the test instead of hanging if the crawl never ends.
async fn crawl(cfg: CrawlConfig) -> Result<Report, BoxError> {
    tokio::time::timeout(LIMIT, run(cfg, pending()))
        .await
        .expect("the crawl did not finish")
}

fn rows(out: &Path) -> Vec<Value> {
    std::fs::read_to_string(out.join("pages.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Every WARC file in `out`, decompressed and joined in file order.
fn warc_text(out: &Path) -> String {
    let mut files: Vec<_> = std::fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".warc.gz"))
        .collect();
    files.sort();
    let mut bytes = Vec::new();
    for f in files {
        MultiGzDecoder::new(std::fs::File::open(f).unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn page_hits(web: &mockweb::MockWeb) -> u64 {
    web.hits()
        .iter()
        .filter(|h| h.path != "/robots.txt")
        .count() as u64
}

fn errors(r: &Report) -> u64 {
    r.errors.values().sum()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// One reply from a test site.
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay: Duration,
}

impl Reply {
    fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
            delay: Duration::ZERO,
        }
    }

    fn html(body: impl Into<String>) -> Self {
        Self::new(200)
            .header("content-type", "text/html")
            .body(body)
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn body(self, body: impl Into<String>) -> Self {
        Self {
            body: body.into(),
            ..self
        }
    }

    fn delay(self, delay: Duration) -> Self {
        Self { delay, ..self }
    }
}

type Log = Arc<Mutex<Vec<(String, String, Instant)>>>;

/// A hand-written site on 127.0.0.1 answering for any host name: every request is logged as
/// (host, path, arrival time), and `max_active` is the most requests it was ever serving at once.
struct Site {
    port: u16,
    log: Log,
    max_active: Arc<AtomicUsize>,
    app: Router,
    server: Mutex<Option<JoinHandle<()>>>,
}

impl Site {
    /// Takes the site off the network, as if the connection had dropped: connecting to its port
    /// is refused until `up`. Requests already being answered still finish.
    async fn down(&self) {
        let server = self.server.lock().unwrap().take();
        if let Some(server) = server {
            server.abort();
            let _ = server.await; // the listener is closed once the task is gone
        }
    }

    /// Back on the network, on the same port.
    async fn up(&self) {
        let listener = TcpListener::bind(("127.0.0.1", self.port)).await.unwrap();
        let app = self.app.clone();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        *self.server.lock().unwrap() = Some(server);
    }

    fn url(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.port)).unwrap()
    }

    fn resolve(&self, hosts: &[&str]) -> Vec<(String, SocketAddr)> {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        hosts.iter().map(|h| (h.to_string(), addr)).collect()
    }

    fn requests(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn hits(&self, host: &str, path: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter()
            .filter(|(h, p, _)| h == host && p == path)
            .count()
    }

    /// (path, arrival) of every request to `host`, in arrival order.
    fn times(&self, host: &str) -> Vec<(String, Instant)> {
        let log = self.log.lock().unwrap();
        let mut t: Vec<_> = log
            .iter()
            .filter(|(h, _, _)| h == host)
            .map(|(_, p, at)| (p.clone(), *at))
            .collect();
        t.sort_by_key(|(_, at)| *at);
        t
    }
}

/// `route(host, path, n)` answers each request: `host` is the Host header (with the port), and
/// `n` counts the earlier requests for the same host and path.
async fn serve(route: impl Fn(&str, &str, usize) -> Reply + Send + Sync + 'static) -> Site {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Log::default();
    let max_active = Arc::new(AtomicUsize::new(0));
    let state = (
        Arc::new(route),
        log.clone(),
        Arc::new(AtomicUsize::new(0)),
        max_active.clone(),
    );
    let app = Router::new().fallback(move |headers: HeaderMap, uri: Uri| {
        let (route, log, active, max_active) = state.clone();
        async move {
            let host = headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let name = host.split(':').next().unwrap_or_default().to_owned();
            let path = uri.path().to_owned();
            let n = {
                let mut log = log.lock().unwrap();
                let n = log
                    .iter()
                    .filter(|(h, p, _)| *h == name && *p == path)
                    .count();
                log.push((name, path.clone(), Instant::now()));
                n
            };
            let reply = route(&host, &path, n);
            max_active.fetch_max(active.fetch_add(1, SeqCst) + 1, SeqCst);
            tokio::time::sleep(reply.delay).await;
            active.fetch_sub(1, SeqCst);
            let mut headers = HeaderMap::new();
            for (name, value) in reply.headers {
                headers.insert(
                    HeaderName::from_static(name),
                    HeaderValue::from_str(&value).unwrap(),
                );
            }
            (
                StatusCode::from_u16(reply.status).unwrap(),
                headers,
                reply.body,
            )
                .into_response()
        }
    });
    let server = tokio::spawn({
        let app = app.clone();
        async move {
            let _ = axum::serve(listener, app).await;
        }
    });
    Site {
        port,
        log,
        max_active,
        app,
        server: Mutex::new(Some(server)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stops_at_the_budget_and_writes_every_output() {
    let mock = MockConfig {
        hosts: 50,
        page_words: 500,
        latency_ms: (1, 3),
        ..Default::default()
    };
    let web = mockweb::start(mock, 0).await.unwrap();
    let out = out_dir("budget");
    let cfg = CrawlConfig {
        budget: 300,
        ..config(web.seeds(50), &out, web.resolve_overrides())
    };
    let r = crawl(cfg).await.unwrap();

    // Exactly the budget of page fetches was started, and each ended as a response or an error.
    assert_eq!(page_hits(&web), 300);
    assert_eq!(r.pages + errors(&r), 300);
    // One row per fetch; every 2xx HTML page archived.
    let rows = rows(&out);
    assert_eq!((rows.len() as u64, r.store.records), (300, 300));
    let archived = rows
        .iter()
        .filter(|r| r["status"] == 200 && r["simhash"].is_string())
        .count() as u64;
    assert_eq!(r.store.warc_records, archived);
    assert!(archived > 200, "{archived}");
    let warc = warc_text(&out);
    assert_eq!(warc.matches("WARC-Type: response").count() as u64, archived);
    assert!(out.join("crawl-00000.warc.gz").exists());
    // report.json: the returned report plus the settings it ran with.
    let json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("report.json")).unwrap()).unwrap();
    assert_eq!(json["pages"], r.pages);
    assert_eq!(json["store"]["records"], 300);
    assert_eq!(json["frontier"]["hosts"], r.frontier.hosts);
    let config = &json["config"];
    assert_eq!(
        (config["budget"].as_u64(), config["concurrency"].as_u64()),
        (Some(300), Some(64))
    );
    assert_eq!(config["seeds"], 50);
    assert_eq!(config["user_agent"], "McCrawl/0.1 (+test)");
    assert_eq!(config["min_delay_secs"], 0.005);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ends_by_itself_once_every_reachable_page_is_fetched() {
    let mock = MockConfig {
        hosts: 10,
        pages_per_host: 30,
        links_per_page: 10,
        page_words: 300,
        latency_ms: (0, 0),
        cross_host_pct: 0,
    };
    let web = mockweb::start(mock, 0).await.unwrap();
    let out = out_dir("exhaust");
    // h4..h9 behave normally: robots.txt 404, no Crawl-delay, no 429s.
    let seeds = web.seeds(10).split_off(4);
    let r = crawl(config(seeds, &out, web.resolve_overrides()))
        .await
        .unwrap();

    let rows = rows(&out);
    let fetched: HashSet<&str> = rows.iter().map(|r| r["url"].as_str().unwrap()).collect();
    assert_eq!(fetched.len(), rows.len(), "a URL was fetched twice");
    for row in &rows {
        assert_eq!(row["status"], 200, "{}", row["url"]);
        assert!(!row["title"].as_str().unwrap().is_empty());
        for link in row["links"].as_array().unwrap() {
            let url = link["url"].as_str().unwrap();
            assert!(fetched.contains(url), "{url} was linked but never fetched");
        }
    }
    assert_eq!(r.pages, rows.len() as u64);
    assert!(r.pages > 100, "{}", r.pages);
    assert_eq!((r.frontier.queued, r.frontier.hosts), (0, 6));
    assert_eq!(r.store.warc_records, r.pages);
    assert!(
        r.store.near_dups > 0,
        "the mock plants near-duplicate pages"
    );
    // Per host: robots.txt first and once, then each page once.
    let mut by_host: HashMap<String, Vec<mockweb::Hit>> = HashMap::new();
    for h in web.hits() {
        by_host.entry(h.host.clone()).or_default().push(h);
    }
    assert_eq!(by_host.len(), 6);
    for (host, mut hits) in by_host {
        hits.sort_by_key(|h| h.at);
        assert_eq!(hits[0].path, "/robots.txt", "{host}");
        let paths: HashSet<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths.len(),
            hits.len(),
            "{host}: a path was requested twice"
        );
    }
    std::fs::remove_dir_all(&out).ok();
}

const HOME: &str = r#"<title>Home</title><link rel="canonical" href="/">
<a href="/moved">moved</a> <a href="/loop/0">loop</a> <a href="/gone">gone</a>
<a href="/doc.pdf">pdf</a> <a href="/blocked/x">blocked</a> <a href="/nf" rel="nofollow">nf</a>
<a href="/meta-nf">meta</a> <a href="/big">big</a>"#;

const RETRY_HOME: &str = r#"<a href="/flaky">f</a> <a href="/busy">b</a>
<a href="/unavailable">u</a> <a href="/down">d</a> <a href="/corrupt">c</a>
<a href="http://retry.test:1/refused">r</a>"#;

/// Five hosts on one test site, plus one whose robots.txt can't be reached:
/// - `a.test`: robots.txt Disallow, a cross-host redirect, an endless redirect chain, an HTML 404
///   over the size cap, a PDF, both kinds of nofollow, a 200 over the cap;
/// - `b.test`: the redirect's target (a 203), then a retried redirect onto a URL that needs both
///   of its own retries;
/// - `retry.test`: 500 once, 429 and 503 with Retry-After once, 500 always, a corrupt gzip body
///   (not retried), connection refused;
/// - `dead.test`: every page 500, and `deadnet.test`: every page refused, so each is dropped
///   after 5 failures in a row;
/// - `norobots.test` (port 1): robots.txt unreachable, so nothing is fetched and it's dropped.
fn scenario(host: &str, path: &str, n: usize) -> Reply {
    let (name, port) = host.split_once(':').unwrap();
    match (name, path) {
        (_, "/robots.txt") => Reply::new(200).body("User-agent: *\nDisallow: /blocked\n"),
        ("a.test", "/") => Reply::html(HOME),
        ("a.test", "/gone") => Reply::new(404)
            .header("content-type", "text/html")
            .body(format!(r#"<a href="/from-404">x</a>{}"#, "x".repeat(5000))),
        ("a.test", "/moved") => {
            Reply::new(301).header("location", format!("http://b.test:{port}/landing"))
        }
        ("a.test", "/doc.pdf") => Reply::new(200)
            .header("content-type", "application/pdf")
            .body("%PDF-1.4"),
        ("a.test", "/meta-nf") => {
            Reply::html(r#"<meta name="robots" content="noindex, nofollow"><a href="/never">x</a>"#)
        }
        ("a.test", "/big") => Reply::html("x".repeat(10_000)),
        ("a.test", p) if p.starts_with("/loop/") => {
            let k: u32 = p["/loop/".len()..].parse().unwrap();
            Reply::new(302).header("location", format!("/loop/{}", k + 1))
        }
        ("b.test", "/landing") => Reply {
            status: 203,
            ..Reply::html(r#"<title>Landed</title><a href="/bounce">b</a>"#)
        },
        ("b.test", "/bounce") if n == 0 => Reply::new(500),
        ("b.test", "/bounce") => Reply::new(302).header("location", "/after"),
        ("b.test", "/after") if n < 2 => Reply::new(500),
        ("b.test", "/after") => Reply::html("after"),
        ("retry.test", "/") => Reply::html(RETRY_HOME),
        ("retry.test", "/corrupt") => Reply::html("not gzip").header("content-encoding", "gzip"),
        ("retry.test", "/flaky") if n == 0 => Reply::new(500),
        ("retry.test", "/busy") if n == 0 => Reply::new(429).header("retry-after", "1"),
        ("retry.test", "/unavailable") if n == 0 => Reply::new(503).header("retry-after", "1"),
        ("retry.test", "/flaky" | "/busy" | "/unavailable") => Reply::html("ok"),
        ("retry.test", "/down") => Reply::new(500),
        ("dead.test", "/") => Reply::html(
            (1..=8)
                .map(|i| format!(r#"<a href="/{i}">{i}</a> "#))
                .collect::<String>(),
        ),
        ("dead.test", _) => Reply::new(500),
        ("deadnet.test", "/") => Reply::html(
            (1..=6)
                .map(|i| format!(r#"<a href="http://deadnet.test:1/{i}">{i}</a> "#))
                .collect::<String>(),
        ),
        _ => Reply::new(404),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_redirects_retries_failures_and_obeys_robots_and_nofollow() {
    let site = serve(scenario).await;
    let out = out_dir("scenario");
    let hosts = [
        "a.test",
        "b.test",
        "retry.test",
        "dead.test",
        "deadnet.test",
    ];
    let mut seeds = ["a.test", "retry.test", "dead.test", "deadnet.test"]
        .map(|h| site.url(h, "/"))
        .to_vec();
    seeds.push(Url::parse("http://norobots.test:1/").unwrap());
    let cfg = CrawlConfig {
        concurrency: 16,
        max_body: 4096,
        ..config(
            seeds,
            &out,
            site.resolve(&[&hosts[..], &["norobots.test"]].concat()),
        )
    };
    let start_ms = unix_ms();
    let r = crawl(cfg).await.unwrap();
    let end_ms = unix_ms();
    let hits = |host: &str, path: &str| site.hits(host, path);

    for host in hosts {
        assert_eq!(hits(host, "/robots.txt"), 1, "{host}");
        assert_eq!(
            site.times(host)[0].0,
            "/robots.txt",
            "{host}: robots.txt must come first"
        );
    }
    // Redirects: followed across hosts (through that host's robots.txt), at most 5 hops.
    assert_eq!(
        (hits("a.test", "/moved"), hits("b.test", "/landing")),
        (1, 1)
    );
    for k in 0..=5 {
        assert_eq!(hits("a.test", &format!("/loop/{k}")), 1, "/loop/{k}");
    }
    assert_eq!(hits("a.test", "/loop/6"), 0, "followed a 6th redirect");
    // A redirect target starts with fresh retries: /bounce used one, /after still gets two.
    assert_eq!(
        (hits("b.test", "/bounce"), hits("b.test", "/after")),
        (2, 3)
    );
    // Never fetched: disallowed by robots.txt, rel=nofollow, linked from a meta-nofollow page,
    // linked from an error page.
    for path in ["/blocked/x", "/nf", "/never", "/from-404"] {
        assert_eq!(hits("a.test", path), 0, "{path}");
    }
    // Fetched once: success, 404, non-HTML, an oversized body.
    for path in ["/", "/gone", "/doc.pdf", "/meta-nf", "/big"] {
        assert_eq!(hits("a.test", path), 1, "{path}");
    }
    // Retried until they succeed, or 3 tries in all; a broken body isn't worth retrying.
    for (path, tries) in [
        ("/flaky", 2),
        ("/busy", 2),
        ("/unavailable", 2),
        ("/down", 3),
        ("/corrupt", 1),
    ] {
        assert_eq!(hits("retry.test", path), tries, "{path}");
    }
    // Retry-After holds back the whole host, not just the URL.
    let times = site.times("retry.test");
    for path in ["/busy", "/unavailable"] {
        let i = times.iter().position(|(p, _)| p == path).unwrap();
        let gap = times[i + 1].1 - times[i].1;
        assert!(
            gap >= Duration::from_millis(950),
            "{path}: next request after {gap:?}"
        );
    }
    // Five failures in a row: dead.test is dropped with /6../8 and the retries unfetched.
    let dead: Vec<String> = site
        .times("dead.test")
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(dead, ["/robots.txt", "/", "/1", "/2", "/3", "/4", "/5"]);

    let status = BTreeMap::from([
        (200, 11),
        (203, 1),
        (301, 1),
        (302, 7),
        (404, 1),
        (429, 1),
        (500, 12),
        (503, 1),
    ]);
    assert_eq!(r.status, status);
    assert_eq!(r.pages, 35);
    // connect: 3 tries of retry.test's refused URL, then deadnet.test's 5 before it's dropped.
    assert_eq!(
        r.errors,
        BTreeMap::from([("connect".into(), 8), ("other".into(), 1)])
    );
    // robots.txt: 5 hosts once, norobots.test 3 times.
    assert_eq!(
        (r.retries, r.redirects, r.non_html, r.robots_fetches),
        (10, 7, 1, 8)
    );
    assert_eq!(
        (
            r.frontier.hosts,
            r.frontier.dead_hosts,
            r.frontier.dropped_disallowed
        ),
        (6, 3, 1)
    );
    assert_eq!((r.store.records, r.store.warc_records), (44, 11));

    // pages.jsonl: what each row says.
    let rows = rows(&out);
    let row = |url: Url| {
        rows.iter()
            .find(|r| r["url"] == url.as_str())
            .unwrap_or_else(|| panic!("no row for {url}"))
    };
    let home_url = site.url("a.test", "/");
    let home = row(home_url.clone());
    assert_eq!(
        (home["title"].as_str(), home["depth"].as_u64()),
        (Some("Home"), Some(0))
    );
    assert_eq!(home["canonical"], home_url.as_str());
    assert_eq!(home["links"].as_array().unwrap().len(), 8);
    assert_eq!(home["links"][5]["url"], site.url("a.test", "/nf").as_str());
    assert_eq!(home["links"][5]["nofollow"], true);
    assert!(home["simhash"].is_string() && home["body_hash"].is_string());
    assert_eq!(home["content_type"], "text/html");
    let fetched_at = home["fetched_at"].as_u64().unwrap();
    assert!((start_ms..=end_ms).contains(&fetched_at), "{fetched_at}");
    // The redirect target keeps the depth, priority and parent of the link that led to it.
    let landing = row(site.url("b.test", "/landing"));
    assert_eq!(
        (landing["status"].as_u64(), landing["title"].as_str()),
        (Some(203), Some("Landed"))
    );
    assert_eq!(
        (landing["depth"].as_u64(), landing["priority"].as_i64()),
        (Some(1), Some(-1))
    );
    assert_eq!(
        (landing["host"].as_str(), landing["parent_url"].as_str()),
        (Some("b.test"), Some(home_url.as_str()))
    );
    assert_eq!(row(site.url("a.test", "/loop/5"))["status"], 302);
    // An HTML error page is recorded but not parsed or archived.
    let gone = row(site.url("a.test", "/gone"));
    assert_eq!(
        (gone["status"].as_u64(), gone["bytes"].as_u64()),
        (Some(404), Some(4096))
    );
    assert_eq!(
        (gone["truncated"].as_bool(), gone["content_type"].as_str()),
        (Some(true), Some("text/html"))
    );
    assert!(gone["simhash"].is_null() && gone["links"].as_array().unwrap().is_empty());
    let big = row(site.url("a.test", "/big"));
    assert_eq!(
        (big["truncated"].as_bool(), big["bytes"].as_u64()),
        (Some(true), Some(4096))
    );
    let pdf = row(site.url("a.test", "/doc.pdf"));
    assert_eq!(
        (pdf["content_type"].as_str(), pdf["bytes"].as_u64()),
        (Some("application/pdf"), Some(0))
    );
    assert!(pdf["simhash"].is_null());
    assert_eq!(row(site.url("a.test", "/meta-nf"))["noindex"], true);
    let refused: Vec<_> = rows
        .iter()
        .filter(|r| r["url"] == "http://retry.test:1/refused")
        .collect();
    assert_eq!(refused.len(), 3);
    for r in refused {
        assert!(r["status"].is_null(), "{r}");
        assert!(r["error"].as_str().unwrap().starts_with("connect"), "{r}");
    }
    let corrupt = row(site.url("retry.test", "/corrupt"));
    assert!(corrupt["status"].is_null() && corrupt["error"].as_str().unwrap().starts_with("other"));
    assert!(!rows.iter().any(|r| r["host"] == "norobots.test"));
    // The WARC holds the 2xx HTML responses only, bodies included; the capped one is marked.
    let warc = warc_text(&out);
    assert_eq!(warc.matches("WARC-Type: response").count(), 11);
    assert_eq!(warc.matches("WARC-Truncated: length").count(), 1);
    let landing_uri = format!("WARC-Target-URI: {}\r\n", site.url("b.test", "/landing"));
    assert!(warc.contains(&landing_uri));
    assert!(warc.contains("<title>Landed</title>"));
    std::fs::remove_dir_all(&out).ok();
}

/// Pages that move on by `<meta http-equiv="refresh">`.
fn refreshing(host: &str, path: &str, _: usize) -> Reply {
    let (name, port) = host.split_once(':').unwrap();
    let meta = |content: &str| {
        Reply::html(format!(
            r#"<meta http-equiv="refresh" content="{content}">"#
        ))
    };
    let hop = |p: &str| p.rsplit('/').next().unwrap().parse::<u32>().unwrap();
    match (name, path) {
        ("r.test", "/") => Reply::html(
            ["/m/0", "/h/0", "/soon", "/late", "/self", "/bare", "/cross"]
                .map(|p| format!(r#"<a href="{p}">x</a> "#))
                .concat(),
        ),
        // Endless chains: only meta refreshes, and every other hop an HTTP redirect.
        ("r.test", p) if p.starts_with("/m/") => meta(&format!("0; url=/m/{}", hop(p) + 1)),
        ("r.test", p) if p.starts_with("/h/") && hop(p) % 2 == 0 => {
            Reply::new(302).header("location", format!("/h/{}", hop(p) + 1))
        }
        ("r.test", p) if p.starts_with("/h/") => meta(&format!("0; url=/h/{}", hop(p) + 1)),
        ("r.test", "/soon") => Reply::html(
            r#"<meta http-equiv="refresh" content="10; url=/after-soon"><a href="/linked">l</a>"#,
        ),
        ("r.test", "/late") => meta("11; url=/after-late"),
        ("r.test", "/self") => meta("0; url=/self"),
        ("r.test", "/bare") => meta("5"),
        ("r.test", "/cross") => meta(&format!("0; url=http://s.test:{port}/landing")),
        _ => Reply::html("the end"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_meta_refresh_within_10_seconds_is_followed_like_a_redirect() {
    let site = serve(refreshing).await;
    let out = out_dir("refresh");
    let home = site.url("r.test", "/");
    let cfg = config(
        vec![home.clone()],
        &out,
        site.resolve(&["r.test", "s.test"]),
    );
    let r = tokio::time::timeout(LIMIT, crawl(cfg))
        .await
        .unwrap()
        .unwrap();
    let hits = |host: &str, path: &str| site.hits(host, path);
    // At most 5 hops, whichever kind of redirect they are.
    for chain in ["m", "h"] {
        for k in 0..=5 {
            assert_eq!(hits("r.test", &format!("/{chain}/{k}")), 1, "/{chain}/{k}");
        }
        assert_eq!(hits("r.test", &format!("/{chain}/6")), 0, "/{chain}/6");
    }
    // A refresh page's own links are followed too; a refresh after 11 s isn't.
    for (path, n) in [
        ("/after-soon", 1),
        ("/linked", 1),
        ("/after-late", 0),
        ("/self", 1),
        ("/bare", 1),
    ] {
        assert_eq!(hits("r.test", path), n, "{path}");
    }
    // To another site, through its robots.txt.
    assert_eq!(
        (hits("s.test", "/robots.txt"), hits("s.test", "/landing")),
        (1, 1)
    );
    // Queued: 5 + 5 hops, /after-soon and /landing (/self was seen already).
    assert_eq!(r.redirects, 12);
    // The target stands in for the link that led to the page: same depth, priority and parent.
    let rows = rows(&out);
    let row = |path: &str| {
        let url = site.url("r.test", path);
        rows.iter()
            .find(|r| r["url"] == url.as_str())
            .unwrap()
            .clone()
    };
    let (soon, after) = (row("/soon"), row("/after-soon"));
    assert_eq!(soon["status"], 200);
    for field in ["depth", "priority", "parent_url"] {
        assert_eq!(after[field], soon[field], "{field}");
    }
    assert_eq!(after["parent_url"], home.as_str());
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_runs_more_fetches_at_once_than_the_concurrency() {
    let site = serve(|_, path, _| {
        let reply = if path == "/robots.txt" {
            Reply::new(404)
        } else {
            Reply::html("leaf")
        };
        reply.delay(Duration::from_millis(30))
    })
    .await;
    let names: Vec<String> = (0..20).map(|i| format!("h{i}.test")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let out = out_dir("slots");
    let seeds = names.iter().map(|h| site.url(h, "/")).collect();
    let cfg = CrawlConfig {
        concurrency: 3,
        ..config(seeds, &out, site.resolve(&names))
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!((r.pages, r.robots_fetches), (20, 20));
    assert_eq!(site.max_active.load(SeqCst), 3);
    // The slots were the limit, not politeness: there was almost always a host allowed.
    assert!(
        r.idle_slot_secs < r.wall_secs / 2.0,
        "{} of {}",
        r.idle_slot_secs,
        r.wall_secs
    );
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_between_requests_to_a_host_and_counts_the_wait() {
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(
            r#"<a href="/1">1</a> <a href="/2">2</a> <a href="/3">3</a> <a href="/4">4</a>"#,
        ),
        _ => Reply::html("leaf"),
    })
    .await;
    let out = out_dir("wait");
    let (tx, all) = progress();
    let cfg = CrawlConfig {
        min_delay: Duration::from_millis(150),
        progress: Some(tx),
        ..config(
            vec![site.url("a.test", "/")],
            &out,
            site.resolve(&["a.test"]),
        )
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!(r.pages, 5);
    let times = site.times("a.test");
    assert_eq!(times.len(), 6);
    for w in times.windows(2) {
        let gap = w[1].1 - w[0].1;
        assert!(
            gap >= Duration::from_millis(145),
            "{} after {gap:?}",
            w[1].0
        );
    }
    // Five 150 ms waits with a free slot and nothing else allowed: that's the politeness cost.
    assert!(
        r.idle_slot_secs >= 0.7 && r.idle_slot_secs <= r.wall_secs,
        "{} of {}",
        r.idle_slot_secs,
        r.wall_secs
    );
    // A snapshot every 250 ms of the ~1 s crawl, counting up; then one saying the output is
    // being saved, with the final counts; then the channel closes.
    let all = snapshots(all).await;
    let (last, during) = all.split_last().expect("snapshots");
    assert!(during.len() >= 2, "{} snapshots", during.len());
    assert!(
        during[0].elapsed >= Duration::from_millis(240),
        "{:?}",
        during[0]
    );
    for w in during.windows(2) {
        let gap = w[1].elapsed.saturating_sub(w[0].elapsed);
        assert!(gap >= Duration::from_millis(200), "{gap:?} apart");
        assert!(w[1].pages >= w[0].pages && w[1].bytes >= w[0].bytes);
    }
    for p in &all {
        assert_eq!(p.status.values().sum::<u64>(), p.pages, "{p:?}");
        assert!(p.pages <= r.pages && p.in_flight <= 1, "{p:?}");
        assert_eq!((p.errors, p.frontier.hosts, p.stopping), (0, 1, false));
    }
    assert!(during.iter().all(|p| !p.saving));
    assert!(last.saving && last.in_flight == 0, "{last:?}");
    assert_eq!((last.pages, last.bytes), (r.pages, r.bytes));
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_lets_fetches_in_flight_finish_then_stops() {
    let mock = MockConfig {
        hosts: 50,
        page_words: 500,
        ..Default::default()
    };
    let web = mockweb::start(mock, 0).await.unwrap();
    let out = out_dir("stop");
    let cfg = CrawlConfig {
        budget: 1_000_000,
        ..config(web.seeds(50), &out, web.resolve_overrides())
    };
    let t = Instant::now();
    let stop = tokio::time::sleep(Duration::from_millis(500));
    let r = tokio::time::timeout(LIMIT, run(cfg, stop))
        .await
        .unwrap()
        .unwrap();
    // The mock answers within 200 ms, so the grace period (10 s) is never used up.
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert!(r.pages > 0);
    // Every request the server saw was finished and recorded.
    assert_eq!(page_hits(&web), r.pages + errors(&r));
    assert_eq!(rows(&out).len() as u64, r.store.records);
    assert!(out.join("report.json").exists());
    // And nothing is sent after `run` returns.
    let sent = web.hits().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(web.hits().len(), sent, "requests sent after run returned");
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grace_period_abandons_fetches_that_never_finish() {
    let site = serve(|_, _, _| Reply::new(200).delay(Duration::from_secs(3600))).await;
    let out = out_dir("grace");
    let (tx, all) = progress();
    let cfg = CrawlConfig {
        grace: Duration::from_millis(800),
        progress: Some(tx),
        ..config(
            vec![site.url("a.test", "/")],
            &out,
            site.resolve(&["a.test"]),
        )
    };
    let t = Instant::now();
    let stop = tokio::time::sleep(Duration::from_millis(200));
    let r = tokio::time::timeout(LIMIT, run(cfg, stop))
        .await
        .unwrap()
        .unwrap();
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(1000) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert_eq!(site.hits("a.test", "/robots.txt"), 1);
    assert_eq!((r.pages, r.robots_fetches, r.store.records), (0, 0, 0));
    // During the grace period the snapshots say so, with the hung fetch still in flight; the
    // last one, saving, still counts it (it is abandoned after).
    let all = snapshots(all).await;
    let (last, during) = all.split_last().expect("snapshots");
    assert!(
        during
            .iter()
            .any(|p| p.stopping && !p.saving && p.in_flight == 1),
        "{during:?}"
    );
    assert!(
        last.saving && last.stopping && last.in_flight == 1 && last.pages == 0,
        "{last:?}"
    );
    assert!(out.join("report.json").exists());
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_failure_stops_the_crawl_with_its_error() {
    let mock = MockConfig {
        hosts: 50,
        page_words: 500,
        latency_ms: (0, 0),
        ..Default::default()
    };
    let web = mockweb::start(mock, 0).await.unwrap();
    let out = out_dir("storefail");
    // The first rotation lands on a leftover file, which the store refuses to overwrite.
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("crawl-00001.warc.gz"), "keep").unwrap();
    let cfg = CrawlConfig {
        budget: 1_000_000,
        warc_rotate_at: 1,
        ..config(web.seeds(50), &out, web.resolve_overrides())
    };
    let err = crawl(cfg).await.unwrap_err();
    let io = err
        .downcast_ref::<io::Error>()
        .expect("the store's io::Error");
    assert_eq!(io.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read(out.join("crawl-00001.warc.gz")).unwrap(),
        b"keep"
    );
    assert!(!out.join("report.json").exists());
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_bad_settings_before_touching_disk_or_network() {
    let site = serve(|_, _, _| Reply::html("x")).await;
    let out = out_dir("invalid");
    let base = || {
        config(
            vec![site.url("a.test", "/")],
            &out,
            site.resolve(&["a.test"]),
        )
    };
    let day = Duration::from_secs(24 * 60 * 60);
    let past_day = day + Duration::from_millis(1);
    let bad = [
        (
            "concurrency 0",
            CrawlConfig {
                concurrency: 0,
                ..base()
            },
        ),
        (
            "k NaN",
            CrawlConfig {
                delay_factor: f64::NAN,
                ..base()
            },
        ),
        (
            "k negative",
            CrawlConfig {
                delay_factor: -0.1,
                ..base()
            },
        ),
        (
            "k too big",
            CrawlConfig {
                delay_factor: 1000.1,
                ..base()
            },
        ),
        (
            "k infinite",
            CrawlConfig {
                delay_factor: f64::INFINITY,
                ..base()
            },
        ),
        (
            "min_delay",
            CrawlConfig {
                min_delay: past_day,
                ..base()
            },
        ),
        (
            "robots_retry",
            CrawlConfig {
                robots_retry: Duration::MAX,
                ..base()
            },
        ),
        (
            "grace",
            CrawlConfig {
                grace: past_day,
                ..base()
            },
        ),
        (
            "explore too big",
            CrawlConfig {
                explore: 1.1,
                ..base()
            },
        ),
        (
            "explore negative",
            CrawlConfig {
                explore: -0.1,
                ..base()
            },
        ),
        (
            "explore NaN",
            CrawlConfig {
                explore: f64::NAN,
                ..base()
            },
        ),
        (
            "outage_pause",
            CrawlConfig {
                outage_pause: past_day,
                ..base()
            },
        ),
        (
            "user agent",
            CrawlConfig {
                user_agent: "bad\nagent".into(),
                ..base()
            },
        ),
    ];
    let mut bad = Vec::from(bad);
    for save_every in [Duration::ZERO, day + Duration::from_nanos(1)] {
        let cfg = CrawlConfig {
            save_every,
            ..base()
        };
        bad.push(("save_every", cfg));
    }
    for rate in [0.0, 0.000_9, -1.0, 1e6 + 1.0, f64::NAN, f64::INFINITY] {
        let cfg = CrawlConfig {
            max_rate: Some(rate),
            ..base()
        };
        bad.push(("max_rate", cfg));
    }
    for render in [65, usize::MAX] {
        let cfg = CrawlConfig { render, ..base() };
        bad.push(("render", cfg));
    }
    for (what, cfg) in bad {
        assert!(crawl(cfg).await.is_err(), "{what} accepted");
        assert!(!out.exists(), "{what}: created the output directory");
    }
    assert_eq!(site.requests(), 0);
    // The limits themselves are fine. Budget 0 fetches nothing, not even robots.txt.
    let edge = CrawlConfig {
        budget: 0,
        delay_factor: 1000.0,
        min_delay: day,
        robots_retry: day,
        grace: day,
        outage_pause: day,
        save_every: day,
        max_rate: Some(1e6),
        render: 64,
        ..base()
    };
    let r = crawl(edge).await.unwrap();
    assert_eq!((r.pages, r.robots_fetches, r.store.records), (0, 0, 0));
    assert_eq!(site.requests(), 0);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_crawl_finishes_and_its_output_is_never_overwritten() {
    let site = serve(|_, _, _| Reply::html("x")).await;
    let out = out_dir("empty");
    let r = crawl(config(Vec::new(), &out, Vec::new())).await.unwrap();
    assert_eq!((r.pages, r.robots_fetches, r.store.records), (0, 0, 0));
    let report = std::fs::read(out.join("report.json")).unwrap();
    // The same directory again: refused before anything is fetched, earlier output untouched.
    let again = config(
        vec![site.url("a.test", "/")],
        &out,
        site.resolve(&["a.test"]),
    );
    let err = crawl(again).await.unwrap_err();
    let io = err.downcast_ref::<io::Error>().expect("an io::Error");
    assert_eq!(io.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(out.join("report.json")).unwrap(), report);
    assert_eq!(site.requests(), 0);
    std::fs::remove_dir_all(&out).ok();
    // A leftover report.json alone: the crawl runs, but its report won't replace the old one.
    let out = out_dir("leftover");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("report.json"), "keep").unwrap();
    let err = crawl(config(Vec::new(), &out, Vec::new()))
        .await
        .unwrap_err();
    let io = err.downcast_ref::<io::Error>().expect("an io::Error");
    assert_eq!(io.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(out.join("report.json")).unwrap(), b"keep");
    std::fs::remove_dir_all(&out).ok();
}

#[test]
fn a_seeds_file_skips_comments_and_blanks_and_warns_about_other_lines() {
    let long = format!("https://a.com/{}", "x".repeat(3000)); // over the URL length limit
    let text = format!(
        "\u{feff}# docs\n\nhttps://Docs.Rust-lang.org/book/#intro   # the book\n  http://a.com:80/x?  \n\
         ftp://files.example.com/\nexample.com\nhttps://b.com/ trailing words\n\
         https://c.com/\t#tab comment\r\n{long}\nhttps://d.com/ ##\n#https://e.com/\n"
    );
    let (seeds, warnings) = parse_seeds(&text);
    let seeds: Vec<&str> = seeds.iter().map(Url::as_str).collect();
    assert_eq!(
        seeds,
        [
            "https://docs.rust-lang.org/book/",
            "http://a.com/x",
            "https://c.com/",
            "https://d.com/"
        ]
    );
    let lines: Vec<&str> = warnings
        .iter()
        .map(|w| w.split(':').next().unwrap())
        .collect();
    assert_eq!(lines, ["line 5", "line 6", "line 7", "line 9"]);
    assert!(
        warnings[0].ends_with(" ftp://files.example.com/"),
        "{}",
        warnings[0]
    );
    assert!(warnings[2].ends_with(" https://b.com/ trailing words"));
    // A long line is cut to 100 characters.
    let cut = &warnings[3];
    assert!(cut.ends_with(&format!("{}…", &long[..100])), "{cut}");
    assert!(cut.chars().count() < 160);
    assert_eq!(parse_seeds(""), (vec![], vec![]));
    assert_eq!(parse_seeds("\n  \n# only comments\n"), (vec![], vec![]));
}

#[test]
fn the_user_agent_needs_a_contact_site_owners_can_use() {
    assert_eq!(
        user_agent("https://example.com/bot").unwrap(),
        "McCrawl/0.1 (+https://example.com/bot)"
    );
    assert_eq!(
        user_agent("crawler@example.com").unwrap(),
        "McCrawl/0.1 (+crawler@example.com)"
    );
    assert!(user_agent("http://example.com").is_ok());
    let edge = format!("https://example.com/{}", "a".repeat(236));
    assert_eq!(edge.len(), 256);
    assert!(user_agent(&edge).is_ok(), "256 bytes is the limit");
    let too_long = edge.clone() + "a";
    let bad = [
        "",
        "example.com",
        "ftp://example.com/",
        "https://",
        "mailto:me",
        "me@localhost",
        "@example.com",
        "me@.com",
        "me@example.com.",
        "a@b@c.com",
        "https://example.com/(x)",
        "https://example.com/a\\b",
        "https://exam ple.com/",
        "me@exämple.com",
        "https://example.com/\n",
        &too_long,
    ];
    for contact in bad {
        assert!(user_agent(contact).is_err(), "{contact:?} accepted");
    }
}

/// 60 hosts, one page each, robots.txt answering 404 at once.
fn one_page_hosts(n: usize) -> (Vec<String>, impl Fn(&str, &str, usize) -> Reply) {
    let names = (0..n).map(|i| format!("h{i}.test")).collect();
    let route = |_: &str, path: &str, _: usize| match path {
        "/robots.txt" => Reply::new(404),
        _ => Reply::html("leaf"),
    };
    (names, route)
}

/// Waits until the site has served `n` requests.
async fn served(site: &Site, n: usize) {
    let t = Instant::now();
    while site.requests() < n {
        assert!(t.elapsed() < LIMIT, "only {} requests", site.requests());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_outage_pauses_the_crawl_at_no_cost() {
    let (names, route) = one_page_hosts(60);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let site = serve(route).await;
    let out = out_dir("outage");
    let (tx, all) = progress();
    let cfg = CrawlConfig {
        // Each host's page waits 300 ms after its robots.txt: time to take the site down.
        min_delay: Duration::from_millis(300),
        outage_pause: Duration::from_millis(50),
        progress: Some(tx),
        ..config(
            names.iter().map(|h| site.url(h, "/")).collect(),
            &out,
            site.resolve(&names),
        )
    };
    let crawl = tokio::spawn(crawl(cfg));
    // Every robots.txt answered, then the network goes for 900 ms, before any page is asked for.
    served(&site, 60).await;
    site.down().await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    site.up().await;
    let r = crawl.await.unwrap().unwrap();

    assert_eq!((r.outages, r.pages, r.frontier.dead_hosts), (1, 60, 0));
    // Only the 16 failures that revealed the outage count (each retried once it was over); any
    // fetch still running when it was noticed was excused.
    assert_eq!(
        r.errors,
        BTreeMap::from([("connect".into(), 16 + r.excused)])
    );
    assert_eq!(r.retries, 16);
    // Paused from ~300 ms (the first page fetches) until a probe connected after the 900 ms.
    assert!(
        (0.5..5.0).contains(&r.outage_secs),
        "{} s paused",
        r.outage_secs
    );
    // Every page fetched once with success; the probes sent no request at all.
    let rows = rows(&out);
    let ok = rows.iter().filter(|r| r["status"] == 200).count();
    assert_eq!((ok, rows.len() as u64), (60, 60 + 16 + r.excused));
    assert_eq!(site.requests(), 60 + 60);
    // The live display said so while it lasted.
    let all = snapshots(all).await;
    assert!(all.iter().any(|p| p.paused), "never shown as paused");
    assert!(!all.last().unwrap().paused);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_that_never_comes_back_still_ends_the_crawl() {
    let (names, route) = one_page_hosts(20);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let site = serve(route).await;
    let out = out_dir("outage-forever");
    let cfg = CrawlConfig {
        min_delay: Duration::from_millis(300),
        // Probes at 5, 10, 20, 40 and then every 80 ms: 12 failures give up after ~0.7 s.
        outage_pause: Duration::from_millis(5),
        // Exactly the 3 attempts of each of the 20 pages that count.
        budget: 60,
        ..config(
            names.iter().map(|h| site.url(h, "/")).collect(),
            &out,
            site.resolve(&names),
        )
    };
    let crawl = tokio::spawn(crawl(cfg));
    served(&site, 20).await;
    site.down().await;
    let r = crawl.await.unwrap().unwrap();
    // Each give-up lets 16 more failures count, until every page has used up its 2 retries.
    // By then every host is waiting, so all their fetches start at once: 16 reveal the next
    // outage and the rest are excused, which costs no budget and no retry.
    assert_eq!(r.pages, 0);
    assert!(r.outages >= 2 && r.excused >= 1, "{r:?}");
    let counted = r.errors["connect"] - r.excused;
    assert_eq!(counted, 20 * 3, "{r:?}");
    assert_eq!(r.retries, 20 * 2, "{r:?}");
    assert!(r.outage_secs > 0.5, "{r:?}");
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_rate_spaces_out_the_fetches() {
    let (names, route) = one_page_hosts(30);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let site = serve(route).await;
    let out = out_dir("rate");
    let cfg = CrawlConfig {
        max_rate: Some(50.0),
        ..config(
            names.iter().map(|h| site.url(h, "/")).collect(),
            &out,
            site.resolve(&names),
        )
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!((r.pages, r.robots_fetches), (30, 30));
    // 60 fetches at 50 a second start 20 ms apart, though 64 slots were free. They are timed
    // at the server, where a busy machine can delay one arrival a little, so every 5 gaps are
    // checked together: 100 ms, less slack.
    let mut at: Vec<Instant> = site.log.lock().unwrap().iter().map(|e| e.2).collect();
    at.sort();
    for w in at.windows(6) {
        let span = w[5] - w[0];
        assert!(span >= Duration::from_millis(70), "5 fetches in {span:?}");
    }
    assert!(r.wall_secs >= 59.0 * 0.02, "{}", r.wall_secs);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sites_that_never_answer_are_not_an_outage() {
    // 30 hosts on a port nobody listens on: 90 robots.txt failures, nearly all in a row. Only
    // page failures can reveal an outage, so the one live host is crawled without a pause.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = closed.local_addr().unwrap();
    drop(closed);
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        _ => Reply::html("leaf"),
    })
    .await;
    let mut resolve = site.resolve(&["live.test"]);
    let mut seeds = vec![site.url("live.test", "/")];
    for i in 0..30 {
        let host = format!("dead{i}.test");
        resolve.push((host.clone(), dead_addr));
        // The fetcher takes the port from the URL, as reqwest does with its DNS overrides.
        seeds.push(Url::parse(&format!("http://{host}:{}/", dead_addr.port())).unwrap());
    }
    let out = out_dir("dead-sites");
    let cfg = CrawlConfig {
        outage_pause: Duration::from_secs(60),
        ..config(seeds, &out, resolve)
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!((r.outages, r.excused, r.pages), (0, 0, 1), "{r:?}");
    assert_eq!((r.robots_fetches, r.frontier.dead_hosts), (1 + 30 * 3, 30));
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fetches_running_when_an_outage_is_noticed_are_given_back() {
    // 30 hosts whose pages answer 503 once (so the next fetch of each is a retry, 600 ms later
    // with the backoff), and slow.test, whose robots.txt answers after 1.2 s with a redirect
    // to a port nobody listens on.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = closed.local_addr().unwrap().port();
    drop(closed);
    let site = serve(move |host, path, n| match path {
        "/robots.txt" if host.starts_with("slow.test") => Reply::new(301)
            .header(
                "location",
                format!("http://slow.test:{dead_port}/robots.txt"),
            )
            .delay(Duration::from_millis(1200)),
        "/robots.txt" => Reply::new(404),
        _ if n == 0 => Reply::new(503),
        _ => Reply::html("leaf"),
    })
    .await;
    let (names, _) = one_page_hosts(30);
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    names.push("slow.test");
    let out = out_dir("outage-running");
    let cfg = CrawlConfig {
        min_delay: Duration::from_millis(300),
        outage_pause: Duration::from_millis(50),
        robots_retry: Duration::from_millis(50),
        ..config(
            names.iter().map(|h| site.url(h, "/")).collect(),
            &out,
            site.resolve(&names),
        )
    };
    let crawl = tokio::spawn(crawl(cfg));
    // 31 robots.txt requests and 30 first page requests (the 503s), then the network goes.
    // The retries fail from ~0.9 s, revealing the outage while slow.test's robots.txt fetch
    // is still running; it fails at ~1.2 s and is given back.
    served(&site, 61).await;
    site.down().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    site.up().await;
    let r = crawl.await.unwrap().unwrap();

    assert_eq!(r.outages, 1, "{r:?}");
    // Page fetches still running were excused too (how many depends on timing).
    let pages_excused = r.errors["connect"] - 16;
    assert_eq!(
        r.excused,
        pages_excused + 1,
        "slow.test's robots.txt: {r:?}"
    );
    // Retries started, those given back not counted: the 16 that failed, then all 30 again.
    assert_eq!(r.retries, 16 + 30, "{r:?}");
    assert_eq!(r.status.get(&200), Some(&30));
    // slow.test: the attempt caught in the outage didn't count, so 3 more were made before
    // the host was given up.
    assert_eq!(site.hits("slow.test", "/robots.txt"), 1 + 3);
    assert_eq!(r.frontier.dead_hosts, 1);
    std::fs::remove_dir_all(&out).ok();
}

/// The front page links to 10 pages with "bad" link text, then 10 with "good" link text. A
/// guesser that likes "good" fetches those first; breadth-first takes them in the order found.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_guesser_fetches_the_likeliest_links_first() {
    let site = serve(|_, path, _| match path {
        "/" => Reply::html(
            (0..10)
                .map(|i| format!("<a href=/bad-{i}>bad</a> "))
                .chain((0..10).map(|i| format!("<a href=/good-{i}>good</a> ")))
                .collect::<String>(),
        ),
        _ => Reply::html("x"),
    })
    .await;
    let model = out_dir("guesser-model");
    common::word_model(&model, &[("a:good", 5.0)]);
    let g = mccrawl::guesser::Guesser::load(&model).unwrap();
    let (src, dst) = (site.url("a.test", "/"), site.url("a.test", "/x"));
    assert!(g.score(&src, &dst, "good", false) > 0.99 && g.score(&src, &dst, "bad", false) == 0.5);
    // The pages each crawl fetched after the front page, in order.
    let order = |host: &'static str, guesser: Option<PathBuf>| {
        let site = &site;
        async move {
            let out = out_dir(&format!("order-{host}"));
            let cfg = CrawlConfig {
                budget: 11,
                guesser: guesser.clone(),
                ..config(vec![site.url(host, "/")], &out, site.resolve(&[host]))
            };
            let r = crawl(cfg).await.unwrap();
            assert_eq!(r.pages, 11);
            let report: Value =
                serde_json::from_slice(&std::fs::read(out.join("report.json")).unwrap()).unwrap();
            assert_eq!(report["config"]["guesser"], serde_json::json!(guesser));
            std::fs::remove_dir_all(&out).ok();
            let paths: Vec<String> = site.times(host).into_iter().map(|(p, _)| p).collect();
            assert_eq!(paths[..2], ["/robots.txt", "/"]);
            paths[2..]
                .iter()
                .map(|p| p[1..p.find('-').unwrap()].to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(order("a.test", Some(model.clone())).await, vec!["good"; 10]);
    assert_eq!(order("b.test", None).await, vec!["bad"; 10]);
    std::fs::remove_dir_all(&model).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn links_picked_at_random_are_fetched_whatever_the_guesser_says() {
    let site = serve(|_, path, _| match path {
        "/" => Reply::html(
            "<a href=/bad-1>bad</a> <a href=/good-1>good</a> <a href=/bad-moved>bad</a> \
             <a href=/good-2>good</a>",
        ),
        "/bad-moved" => Reply::new(302).header("location", "/target"),
        _ => Reply::html("x"),
    })
    .await;
    let model = out_dir("explore-model");
    common::word_model(&model, &[("a:good", 5.0)]);
    let out = out_dir("explore");
    let cfg = CrawlConfig {
        guesser: Some(model.clone()),
        explore: 1.0,
        ..config(
            vec![site.url("a.test", "/")],
            &out,
            site.resolve(&["a.test"]),
        )
    };
    assert_eq!(crawl(cfg).await.unwrap().pages, 6);
    let got: Vec<_> = rows(&out)
        .iter()
        .map(|r| {
            let url = r["url"].as_str().unwrap();
            let path = url[url.rfind('/').unwrap()..].to_owned();
            (path, r["priority"].as_i64().unwrap())
        })
        .collect();
    // The order of the page: the guesser had no say. A redirect stays marked.
    let want = ["/bad-1", "/good-1", "/bad-moved", "/good-2", "/target"].map(|p| (p.into(), 1));
    assert_eq!(got[0], ("/".to_owned(), 0));
    assert_eq!(got[1..], want);
    let report: Value =
        serde_json::from_slice(&std::fs::read(out.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["config"]["explore"], 1.0);
    std::fs::remove_dir_all(&out).ok();
    std::fs::remove_dir_all(&model).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_guesser_stops_the_crawl_before_it_starts() {
    let site = serve(|_, _, _| Reply::html("x")).await;
    let model = out_dir("broken-model");
    common::word_model(&model, &[]);
    std::fs::write(model.join("model.bin"), "not a model").unwrap();
    let missing = out_dir("missing-model");
    for (dir, want) in [(&model, "wrong start"), (&missing, "model.bin")] {
        let out = out_dir("broken");
        let cfg = CrawlConfig {
            guesser: Some(dir.clone()),
            ..config(
                vec![site.url("a.test", "/")],
                &out,
                site.resolve(&["a.test"]),
            )
        };
        let err = crawl(cfg).await.unwrap_err().to_string();
        assert!(
            err.starts_with("link guesser: ") && err.contains(want),
            "{err}"
        );
        assert!(!out.exists(), "{err}: the output was created");
    }
    assert_eq!(site.requests(), 0);
    std::fs::remove_dir_all(&model).ok();
}

// ---------- rendering (these need Chromium) ----------
//
// The sites are addressed as 127.0.0.1: the browser looks names up itself, without the crawl's
// `resolve` overrides.

const HERE: &str = "127.0.0.1";

/// A page that is empty until its script runs.
fn shell(script: &str) -> Reply {
    Reply::html(format!(
        r#"<title>App</title><div id="root"></div><script>{script}</script>"#
    ))
}

/// A script that fills the page's root with `html`.
fn fill(html: &str) -> String {
    format!("document.getElementById('root').innerHTML = '{html}'")
}

/// `/app` writes its text and a link; `/check` is a bot check that would do the same; `/moves`
/// sends the browser to `/elsewhere`; the twins are the same download, written differently.
fn scripted(_: &str, path: &str, _: usize) -> Reply {
    match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(
            r#"<a href="/app">a</a> <a href="/check">c</a> <a href="/moves">m</a>
            <a href="/twin/1">1</a> <a href="/twin/2">2</a>"#,
        ),
        "/app" => shell(&fill(
            r#"<p>Written by the script</p><a href="/from-script">more</a>"#,
        )),
        "/check" => Reply::html(format!(
            r#"<title>Just a moment...</title><div id="root"></div><script>{}</script>"#,
            fill(r#"<a href="/past-the-check">in</a>"#)
        )),
        "/moves" => shell("location.href = '/elsewhere'"),
        _ if path.starts_with("/twin/") => {
            shell("document.getElementById('root').textContent = 'Twin ' + location.pathname")
        }
        _ => Reply::html("<p>leaf</p>"),
    }
}

fn row_at<'a>(rows: &'a [Value], url: &Url) -> &'a Value {
    rows.iter()
        .find(|r| r["url"] == url.as_str())
        .unwrap_or_else(|| panic!("no row for {url}"))
}

fn report_json(out: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(out.join("report.json")).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_rendering_a_shell_is_kept_as_it_was_downloaded() {
    let site = serve(scripted).await;
    let out = out_dir("render-off");
    crawl(config(vec![site.url(HERE, "/")], &out, Vec::new()))
        .await
        .unwrap();
    let rows = rows(&out);
    let app = row_at(&rows, &site.url(HERE, "/app"));
    assert_eq!(
        (&app["rendered"], &app["render_error"], &app["text"]),
        (&Value::from(false), &Value::Null, &Value::from(""))
    );
    for (path, n) in [("/app", 1), ("/from-script", 0), ("/elsewhere", 0)] {
        assert_eq!(site.hits(HERE, path), n, "{path}");
    }
    assert_eq!(report_json(&out)["config"]["render"], 0);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_is_rendered_and_read_as_the_browser_shows_it() {
    let site = serve(scripted).await;
    let out = out_dir("render-on");
    let cfg = CrawlConfig {
        render: 2,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!(errors(&r), 0);
    let rows = rows(&out);
    let at = |path: &str| row_at(&rows, &site.url(HERE, path));
    // The script's text and link, from a second visit.
    let app = at("/app");
    assert_eq!(
        (&app["status"], &app["rendered"], &app["render_error"]),
        (&Value::from(200), &Value::from(true), &Value::Null)
    );
    assert_eq!(app["text"], "Written by the script more");
    assert_eq!(
        app["links"][0]["url"],
        site.url(HERE, "/from-script").as_str()
    );
    // Its link is followed like any other.
    let from = at("/from-script");
    assert_eq!(
        (&from["parent_url"], &from["depth"]),
        (&app["url"], &2.into())
    );
    // A bot check never goes to the browser.
    assert_eq!(at("/check")["rendered"], false);
    // Where a script sends the browser is followed like a redirect; the download is kept.
    let (moves, elsewhere) = (at("/moves"), at("/elsewhere"));
    assert_eq!(
        (&moves["rendered"], &moves["render_error"], &moves["error"]),
        (&Value::from(false), &Value::Null, &Value::Null)
    );
    for field in ["depth", "priority", "parent_url"] {
        assert_eq!(elsewhere[field], moves[field], "{field}");
    }
    assert_eq!(r.redirects, 1);
    // One download, two pages: each hash is of what was read.
    let (one, two) = (at("/twin/1"), at("/twin/2"));
    assert_eq!(
        (&one["text"], &two["text"]),
        (&"Twin /twin/1".into(), &"Twin /twin/2".into())
    );
    assert_ne!(one["body_hash"], two["body_hash"]);
    for (path, n) in [
        ("/", 1),
        ("/app", 2),
        ("/from-script", 1),
        ("/check", 1),
        ("/past-the-check", 0),
        ("/moves", 2),
        ("/elsewhere", 2),
        ("/twin/1", 2),
        ("/twin/2", 2),
    ] {
        assert_eq!(site.hits(HERE, path), n, "{path}");
    }
    assert!(rows.iter().all(|r| r["rendered"].is_boolean()));
    // The download is archived, and after it, for /app and the twins, the browser's version.
    let warc = warc_text(&out);
    assert!(warc.contains(r#"<div id="root"></div><script>"#));
    assert!(warc.contains(r#"<div id="root"><p>Written by the script</p>"#));
    assert_eq!(warc.matches("WARC-Type: conversion").count(), 3);
    assert_eq!(r.store.warc_records, 8);
    assert_eq!(report_json(&out)["config"]["render"], 2);
    // `/app` and the two twins; `/check`, not rendered, is a bot check.
    assert_eq!((r.rendered, r.bot_checks), (3, 1));
    assert_eq!(report_json(&out)["rendered"], 3);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_waits_for_the_site_as_a_fetch_would_and_holds_it_meanwhile() {
    // The script writes for 1 s, so the render takes 2 s at least (1 s more of quiet).
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(r#"<a href="/app">a</a> <a href="/other">o</a>"#),
        "/app" => shell(
            "let n = 0; const t = setInterval(() => { \
             document.getElementById('root').textContent += 'word '; \
             if (++n == 10) clearInterval(t) }, 100)",
        ),
        _ => Reply::html("leaf"),
    })
    .await;
    let out = out_dir("render-wait");
    let delay = Duration::from_millis(400);
    let cfg = CrawlConfig {
        render: 1,
        min_delay: delay,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    crawl(cfg).await.unwrap();
    let times = site.times(HERE);
    let paths: Vec<&str> = times.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["/robots.txt", "/", "/app", "/app", "/other"]);
    let gap = |i: usize| times[i].1 - times[i - 1].1;
    // The browser came the site's usual wait after the download,
    assert!(gap(3) >= delay, "{:?} after the download", gap(3));
    // and nothing else until the render was over and the site's wait after it.
    let held = Duration::from_millis(1500) + delay;
    assert!(gap(4) >= held, "{:?} after the render began", gap(4));
    let app = row_at(&rows(&out), &site.url(HERE, "/app")).clone();
    assert_eq!(app["text"], "word ".repeat(10).trim());
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_costs_a_fetch_and_starts_only_if_the_budget_has_one_left() {
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(r#"<a href="/moves">m</a> <a href="/s/1">1</a> <a href="/s/2">2</a>"#),
        "/moves" => shell("location.href = '/landing'"),
        _ if path.starts_with("/s/") => shell(&fill(r#"<a href="/after">after</a>"#)),
        _ => Reply::html("leaf"),
    })
    .await;
    let out = out_dir("render-budget");
    let cfg = CrawlConfig {
        budget: 6,
        render: 1,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    crawl(cfg).await.unwrap();
    // The home page, two shells and their renders (one moving on), the third shell: none left to
    // render it, nor to fetch where the first one went.
    for (path, n) in [
        ("/", 1),
        ("/moves", 2),
        ("/landing", 1),
        ("/s/1", 2),
        ("/s/2", 1),
        ("/after", 0),
    ] {
        assert_eq!(site.hits(HERE, path), n, "{path}");
    }
    let rows = rows(&out);
    let rendered: Vec<_> = rows.iter().map(|r| r["rendered"].clone()).collect();
    assert_eq!(rendered, [false, false, true, false]);
    let last = row_at(&rows, &site.url(HERE, "/s/2"));
    assert_eq!(
        (&last["render_error"], &last["error"]),
        (&Value::Null, &Value::Null)
    );
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_that_fails_keeps_the_download_and_says_why() {
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(r#"<a href="/app">a</a> <a href="/next">n</a>"#),
        _ => shell(&fill(r#"<a href="/from-script">more</a>"#)),
    })
    .await;
    let out = out_dir("render-fails");
    // The home page, the shell and its render: the budget is spent all the same.
    let cfg = CrawlConfig {
        budget: 3,
        render: 1,
        min_delay: Duration::from_millis(500),
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    let running = tokio::spawn(crawl(cfg));
    // The site goes between the download and the render.
    served(&site, 3).await;
    site.down().await;
    let r = running.await.unwrap().unwrap();
    assert_eq!(r.pages, 2);
    let rows = rows(&out);
    assert_eq!(rows.len(), 2);
    let app = row_at(&rows, &site.url(HERE, "/app"));
    assert_eq!(
        (&app["status"], &app["rendered"], &app["text"]),
        (&Value::from(200), &Value::from(false), &Value::from(""))
    );
    let error = app["render_error"].as_str().unwrap();
    assert!(error.starts_with("render: "), "{error}");
    assert_eq!(site.hits(HERE, "/app"), 1);
    std::fs::remove_dir_all(&out).ok();
}

/// A bot check page that links on.
fn check_page() -> Reply {
    Reply::html(r#"<title>Just a moment...</title><a href="/past-the-check">in</a>"#)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_check_doubles_the_sites_wait_and_five_in_a_row_drop_it() {
    // Check pages and 403s, taking turns.
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(
            (1..=9)
                .map(|i| format!(r#"<a href="/p/{i}">{i}</a> "#))
                .collect::<String>(),
        ),
        "/past-the-check" => Reply::html("<p>in</p>"),
        _ if path.ends_with(['1', '3', '5', '7', '9']) => check_page(),
        _ => Reply::new(403).body("<p>Forbidden</p>"),
    })
    .await;
    let out = out_dir("bot-checks");
    let delay = Duration::from_millis(20);
    let cfg = CrawlConfig {
        min_delay: delay,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!((r.pages, r.frontier.dead_hosts), (6, 1));
    assert_eq!((r.rendered, r.bot_checks), (0, 5));
    // The four pages left: the checks' link was never queued.
    assert_eq!(r.frontier.dropped_dead, 4);
    let times = site.times(HERE);
    assert_eq!(
        times.len(),
        7,
        "robots.txt, the home page and five checks: {times:?}"
    );
    for (i, wait) in [(3, 2), (4, 4), (5, 8), (6, 16)] {
        let gap = times[i].1 - times[i - 1].1;
        assert!(gap >= delay * wait, "{gap:?} before the {i}th visit");
    }
    assert_eq!(
        site.hits(HERE, "/past-the-check"),
        0,
        "a check's links aren't followed"
    );
    let rows = rows(&out);
    for row in &rows {
        let home = row["url"] == site.url(HERE, "/").as_str();
        assert_eq!(row["bot_check"], !home, "{row}");
        assert!(row["render_error"].is_null(), "{row}");
    }
    let statuses: Vec<_> = rows.iter().map(|r| r["status"].as_u64().unwrap()).collect();
    assert!(statuses.contains(&403) && statuses.iter().filter(|&&s| s == 200).count() >= 2);
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_that_turns_the_browser_away_keeps_the_download_and_is_a_bot_check_unless_its_lost()
{
    // Each is a shell when downloaded; the browser's visit after it is answered differently.
    let site = serve(|_, path, n| match (path, n) {
        ("/robots.txt", _) => Reply::new(404),
        ("/", _) => Reply::html(
            r#"<a href="/429">1</a> <a href="/403">2</a> <a href="/404">3</a> <a href="/check">4</a>"#,
        ),
        (_, 0) => shell(&fill(r#"<p>The page</p><a href="/from-script">more</a>"#)),
        ("/check", _) => check_page(),
        _ => Reply::new(path[1..].parse().unwrap()).header("content-type", "text/html").body("<p>No</p>"),
    })
    .await;
    let out = out_dir("render-turned-away");
    let cfg = CrawlConfig {
        render: 1,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    let r = crawl(cfg).await.unwrap();
    assert_eq!((r.pages, r.rendered, r.bot_checks), (5, 0, 3));
    let rows = rows(&out);
    for (path, error, check) in [
        ("/429", "render: the site answered 429", true),
        ("/403", "render: the site answered 403", true),
        ("/404", "render: the site answered 404", false),
        ("/check", "render: the site answered with a bot check", true),
    ] {
        let row = row_at(&rows, &site.url(HERE, path));
        assert_eq!(row["render_error"], error, "{path}");
        assert_eq!(row["bot_check"], check, "{path}");
        // The download, as it was: the status, text and title of the shell.
        assert_eq!(
            (
                &row["status"],
                &row["rendered"],
                &row["text"],
                &row["title"]
            ),
            (
                &Value::from(200),
                &Value::from(false),
                &Value::from(""),
                &Value::from("App")
            ),
            "{path}"
        );
        assert_eq!(site.hits(HERE, path), 2, "{path}");
    }
    assert_eq!(
        site.hits(HERE, "/past-the-check") + site.hits(HERE, "/from-script"),
        0
    );
    let warc = warc_text(&out);
    assert!(
        !warc.contains("WARC-Type: conversion"),
        "nothing rendered is archived"
    );
    std::fs::remove_dir_all(&out).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rendered_page_is_cut_where_a_download_would_be() {
    // 3-byte characters, shifted by 0, 1 and 2 bytes: one of the cuts falls inside one.
    let site = serve(|_, path, _| match path {
        "/robots.txt" => Reply::new(404),
        "/" => Reply::html(r#"<a href="/0">0</a> <a href="/1">1</a> <a href="/2">2</a>"#),
        _ => shell(&format!(
            "document.getElementById('root').textContent = '{}' + '€'.repeat(3000)",
            "a".repeat(path[1..].parse().unwrap())
        )),
    })
    .await;
    let out = out_dir("render-cut");
    let cfg = CrawlConfig {
        render: 1,
        max_body: 5_000,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    crawl(cfg).await.unwrap();
    let rows = rows(&out);
    for path in ["/0", "/1", "/2"] {
        let page = row_at(&rows, &site.url(HERE, path));
        assert_eq!(page["rendered"], true, "{path}");
        let text = page["text"].as_str().unwrap();
        assert!(
            (4_000..5_000).contains(&text.len()),
            "{path}: {} bytes",
            text.len()
        );
    }
    std::fs::remove_dir_all(&out).ok();
}

/// Run in a child process, with `CHROME` set to a program that isn't Chromium, by
/// `a_browser_that_cant_start_stops_the_crawl_before_it_writes_anything`.
#[tokio::test]
#[ignore = "run by a_browser_that_cant_start_stops_the_crawl_before_it_writes_anything"]
async fn crawl_with_a_broken_browser() {
    let Some(out) = std::env::var_os("MCCRAWL_BROKEN_BROWSER") else {
        return;
    };
    let out = PathBuf::from(out);
    let site = serve(scripted).await;
    let cfg = CrawlConfig {
        render: 1,
        ..config(vec![site.url(HERE, "/")], &out, Vec::new())
    };
    let e = crawl(cfg).await.unwrap_err().to_string();
    assert!(
        e.contains("Chromium didn't start: it ended without a word"),
        "{e}"
    );
    assert!(!out.exists(), "something was written");
    assert_eq!(site.requests(), 0);
}

#[test]
fn a_browser_that_cant_start_stops_the_crawl_before_it_writes_anything() {
    let out = out_dir("broken-browser");
    let o = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["crawl_with_a_broken_browser", "--exact", "--ignored"])
        .env("CHROME", "/bin/false")
        .env("MCCRAWL_BROKEN_BROWSER", &out)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && said.contains("1 passed"), "{said}");
}
