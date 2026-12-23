//! The crawl pipeline. One scheduler task owns the frontier and the tally (no locks) and keeps
//! up to `concurrency` fetch tasks running. A fetch task sends 2xx HTML through a small bounded
//! channel to the parse threads, one per core, and waits for its row and links with its slot
//! held, so memory stays bounded when they fall behind. Every fetch comes back to the scheduler
//! as one message, which applies it all in one step: the host's state, the counters, the links
//! and the row, passed on to the store.

use crate::{
    checkpoint::{self, Checkpoint, State, URLS, Usage},
    dedup::{body_hash, simhash},
    fetch::{FetchConfig, FetchError, FetchResponse, Fetcher},
    frontier::{Frontier, FrontierConfig, HostId, Job, Next, Outcome, UrlEntry},
    guesser::{self, Guesser},
    journal::Journal,
    metrics::{Links, Progress, Report, Tally, Totals},
    parse::parse,
    render::{self, Renderer, is_check, is_shell},
    robots::RobotsRules,
    shard::{Event, Mesh},
    store::{self, LinkOut, Mark, PageRecord, Store, StoreMsg, ToStore, WarcPayload},
    urlnorm::{host_key, normalize},
};
use std::{
    collections::VecDeque,
    fs::OpenOptions,
    future::Future,
    io::Write,
    net::SocketAddr,
    num::NonZero,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, sleep, sleep_until},
};
use url::Url;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How often `CrawlConfig::progress` gets a snapshot.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(250);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RETRIES: u8 = 2;
const MAX_REDIRECT_HOPS: u8 = 5;
/// A `<meta http-equiv="refresh">` that moves on within this many seconds is followed like a
/// redirect. Longer ones are mostly sessions timing out (`1800; url=/logout`).
const MAX_REFRESH_DELAY: u64 = 10;
const MAX_HOST_FAILURES: u32 = 5;
const MAX_ROBOTS_ATTEMPTS: u32 = 3;
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// The store channel: room for bursts while bounding memory.
const CHANNEL: usize = 1024;
/// Upper limit for every configured duration, which keeps `Instant` math from overflowing.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Page fetches in a row failing with no response at all before the network counts as down.
const OUTAGE_STREAK: u32 = 16;
/// The pause between probes of a network that is down doubles up to this, or to 16 times the
/// first pause if that is less.
const MAX_OUTAGE_PAUSE: Duration = Duration::from_secs(30);
/// After this many failed probes in a row, fetching resumes anyway (~4.5 min with the default
/// 2 s first pause): the hosts probed may have died while the network works. If it really is
/// still down, the next `OUTAGE_STREAK` failures pause it again.
const OUTAGE_GIVE_UP: u32 = 12;
/// Hosts that answered lately, which a probe tries to connect to.
const PROBE_HOSTS: usize = 8;
/// The most browser tabs open at once (`render`): each can take 100 to 300 MB.
const MAX_RENDER_TABS: usize = 64;

/// Everything but `progress` can be saved and sent to another process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrawlConfig {
    pub seeds: Vec<Url>,
    pub out_dir: PathBuf,
    /// Page fetches to start, retries and redirects included.
    pub budget: u64,
    /// Fetches in flight at once, robots.txt included.
    pub concurrency: usize,
    pub per_host_cap: u32,
    pub min_delay: Duration,
    /// k in the politeness formula; 0 turns the adaptive delay off.
    pub delay_factor: f64,
    pub user_agent: String,
    /// The token matched against robots.txt `User-agent` lines.
    pub robots_agent: String,
    /// DNS overrides, e.g. every mock host → the mock server.
    pub resolve: Vec<(String, SocketAddr)>,
    pub max_body: usize,
    pub robots_retry: Duration,
    /// Gets a snapshot every `PROGRESS_EVERY`. `run` drops it when it returns, which closes
    /// the channel.
    #[serde(skip)]
    pub progress: Option<watch::Sender<Progress>>,
    /// After the shutdown signal, how long fetches in flight get to finish.
    pub grace: Duration,
    /// Start a new WARC file once the current one reaches this many (compressed) bytes.
    pub warc_rotate_at: u64,
    /// At most this many fetches start per second (robots.txt included), evenly spaced. Each
    /// fetch is a new connection, and a home router drops out when they come too fast.
    pub max_rate: Option<f64>,
    /// While the network is down, the first wait before probing it; it doubles each failed round.
    pub outage_pause: Duration,
    /// How often the crawl is saved. A crash loses what came after the last save, no more.
    pub save_every: Duration,
    /// Carry on the crawl saved in `out_dir` instead of starting one: see `checkpoint::resume`.
    pub resume: bool,
    /// The link guesser's directory (`ml/guesser.py export`): each link is queued by its chance of
    /// leading to a good page, best first. `None`: breadth-first (by depth), as older saves were.
    pub guesser: Option<PathBuf>,
    /// The share of the budget, about, for links picked at random instead of by priority, to learn
    /// what the guesser misses. They have the priority `frontier::LOTTERY`. 0 for none.
    #[serde(default)]
    pub explore: f64,
    /// Browser tabs for pages that are empty until their JavaScript runs (`render.rs`), at most 64.
    /// 0 renders nothing, as older saves didn't.
    #[serde(default)]
    pub render: usize,
}

// -----------------------------------------------------------------------------

impl CrawlConfig {
    pub fn new(seeds: Vec<Url>, out_dir: PathBuf) -> Self {
        Self {
            seeds,
            out_dir,
            budget: 100_000,
            // Home-network limit, kept in step with the `--concurrency` default in main.rs.
            concurrency: 128,
            per_host_cap: 500,
            min_delay: Duration::from_secs(1),
            delay_factor: 5.0,
            user_agent: "McCrawl/0.1".into(),
            robots_agent: "mccrawl".into(),
            resolve: Vec::new(),
            max_body: 2 << 20,
            robots_retry: Duration::from_secs(60),
            progress: None,
            grace: Duration::from_secs(10),
            warc_rotate_at: 1 << 30,
            max_rate: None,
            outage_pause: Duration::from_secs(2),
            save_every: Duration::from_secs(60),
            resume: false,
            guesser: None,
            explore: 0.0,
            render: 0,
        }
    }
}

// -----------------------------------------------------------------------------

/// What the coordinator tells a worker.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Order {
    /// Start no more fetches, and give the ones in flight `grace` to finish.
    Stop,
    /// The whole crawl is over: return once idle. Until then an idle worker waits, as another
    /// may still send it URLs.
    Finish,
    /// Send a progress snapshot now, with this number in `links.poll`.
    Poll(u64),
    /// Save now. Workers save when they are told, all at once, so that their saves fit together:
    /// a link one of them has sent is one the other has received, bar the ones on their way.
    Save,
}

// -----------------------------------------------------------------------------

/// What makes a crawl one worker's part of a bigger one.
pub struct Worker {
    pub mesh: Mesh,
    /// Once this closes the coordinator is gone: stop, then finish.
    pub orders: mpsc::UnboundedReceiver<Order>,
}

// -----------------------------------------------------------------------------

/// Shared by every fetch task.
struct Ctx {
    fetcher: Fetcher,
    robots_agent: String,
    parse_tx: mpsc::Sender<ParseJob>,
    /// The browser, if rendering is on.
    renderer: Option<Renderer>,
    /// A rendered page is cut here too: a script can write any amount.
    max_body: usize,
    /// Where a fetch task asks the scheduler for one more of the budget, to render a page.
    budget_tx: mpsc::UnboundedSender<oneshot::Sender<bool>>,
}

// -----------------------------------------------------------------------------

struct ParseJob {
    entry: UrlEntry,
    resp: FetchResponse,
    fetched_at: u64,
    html: Html,
    reply: oneshot::Sender<Answer>,
}

/// What a parse job reads.
enum Html {
    /// The download. A shell comes back unread if it may be rendered.
    Download { may_render: bool },
    /// The browser's version of the page, archived after the download.
    Rendered(String),
    /// The download, after rendering it failed with this error.
    RenderFailed(String),
    /// The download, after the site turned the browser away (a 403, 429 or 503, or a bot check
    /// page) as this says: a bot check.
    Checked(String),
}

/// What the parse pool answers.
enum Answer {
    Page(Box<Output>),
    /// A shell to render: the download back, unread.
    Shell(FetchResponse),
}

// -----------------------------------------------------------------------------

/// What a page fetch leaves behind: its row, the links to follow, where a meta refresh sends it,
/// and whether it was a bot check.
struct Output {
    row: StoreMsg,
    links: Vec<UrlEntry>,
    refresh: Option<Url>,
    check: bool,
}

// -----------------------------------------------------------------------------

/// What the scheduler needs from a page response; the body has gone to the store or the parser.
struct Meta {
    status: u16,
    elapsed: Duration,
    retry_after: Option<Duration>,
    location: Option<String>,
    bytes: u64,
    is_html: bool,
}

// -----------------------------------------------------------------------------

enum Done {
    Robots {
        host: HostId,
        url: Url,
        /// The rules and the response time, or the fetch error.
        result: Result<(RobotsRules, Duration), FetchError>,
        /// `NetWatch::outages` when it started.
        started: u32,
    },
    Page {
        host: HostId,
        entry: UrlEntry,
        result: Result<Meta, FetchError>,
        output: Box<Output>,
        started: u32,
        /// It was given one more of the budget, for a render.
        render: bool,
    },
}

impl Done {
    /// The budget it held while it ran: one for a page, and one more if it was rendered.
    fn budget(&self) -> u64 {
        match self {
            Done::Robots { .. } => 0,
            Done::Page { render, .. } => 1 + u64::from(*render),
        }
    }
}

// -----------------------------------------------------------------------------

/// Tells this machine's network being down from a site being down: `OUTAGE_STREAK` page
/// fetches in a row failing with no response at all, which a working network never shows
/// (pages are only fetched from hosts whose robots.txt answered). No fetch starts while it is
/// down. After `outage_pause`, a probe opens a TCP connection to a few hosts that answered
/// lately, which sends no request to anyone; each probe that fails doubles the pause. The
/// network is back when a probe connects or any fetch gets an answer, and fetching resumes
/// anyway after `OUTAGE_GIVE_UP` failed probes. Fetches that were running when the outage was
/// noticed are given back to the frontier at no cost (`excused`); the ones that revealed it
/// count as usual, so a crawl whose sites really are all dead still ends.
struct NetWatch {
    first_pause: Duration,
    /// Page fetches in a row with no response.
    streak: u32,
    /// Outages noticed so far. A fetch that started before the latest one was caught in it.
    outages: u32,
    /// When the current outage was noticed; `None` while the network works.
    down_since: Option<Instant>,
    pause: Duration,
    probe_at: Instant,
    /// Probes that failed in this outage.
    failed_probes: u32,
    /// (host, port) of hosts that answered lately, newest last.
    recent: VecDeque<(String, u16)>,
}

// -----------------------------------------------------------------------------

impl NetWatch {
    fn new(first_pause: Duration, now: Instant) -> Self {
        Self {
            first_pause,
            streak: 0,
            outages: 0,
            down_since: None,
            pause: first_pause,
            probe_at: now,
            failed_probes: 0,
            recent: VecDeque::new(),
        }
    }

    // -------------------------------------------------------------------------

    fn down(&self) -> bool {
        self.down_since.is_some()
    }

    // -------------------------------------------------------------------------

    /// A fetch finished. `answered`: anything came back (an HTTP status, or bytes that failed
    /// to decode). `started` is `outages` when it began. Returns true if it failed only because
    /// the network was down: it is excused.
    fn finish(
        &mut self,
        started: u32,
        answered: bool,
        page: bool,
        now: Instant,
        tally: &mut Tally,
    ) -> bool {
        if answered {
            self.up(now, tally);
            return false;
        }
        let excused = started < self.outages;
        // robots.txt errors don't count: a host never reached before may simply not exist.
        self.streak += u32::from(page && !excused);
        if !self.down() && self.streak >= OUTAGE_STREAK {
            self.outages += 1;
            tally.outages += 1;
            self.down_since = Some(now);
            self.pause = self.first_pause;
            self.probe_at = now + self.pause;
            self.failed_probes = 0;
        }
        excused
    }

    // -------------------------------------------------------------------------

    /// Remember a host that answered, for probes. Page answers push out older entries; a
    /// robots.txt answer only fills a free place, as a host that answered nothing else may be
    /// on its way out. Pages are only fetched from hosts whose robots.txt answered, so there is
    /// always a host to probe.
    fn answered_by(&mut self, url: &Url, page: bool) {
        let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
            return;
        };
        if !page && self.recent.len() == PROBE_HOSTS {
            return;
        }
        self.recent
            .retain(|(h, p)| (h.as_str(), *p) != (host, port));
        if self.recent.len() == PROBE_HOSTS {
            self.recent.pop_front();
        }
        self.recent.push_back((host.to_owned(), port));
    }

    // -------------------------------------------------------------------------

    /// A probe's result: back up, or wait twice as long before the next one.
    fn probed(&mut self, connected: bool, now: Instant, tally: &mut Tally) {
        if !self.down() {
            return;
        }
        self.failed_probes += u32::from(!connected);
        if connected || self.failed_probes >= OUTAGE_GIVE_UP {
            self.up(now, tally);
        } else {
            let cap = MAX_OUTAGE_PAUSE.min(self.first_pause * 16);
            self.pause = (self.pause * 2).min(cap);
            self.probe_at = now + self.pause;
        }
    }

    // -------------------------------------------------------------------------

    /// The network works: end the outage, if there is one.
    fn up(&mut self, now: Instant, tally: &mut Tally) {
        self.streak = 0;
        if let Some(since) = self.down_since.take() {
            tally.outage += now - since;
        }
    }
}

// -----------------------------------------------------------------------------

/// True if a TCP connection opens to any of `hosts` within 5 s. No request is sent. A DNS
/// override (`resolve`) gives the IP address and the URL the port, as in the fetcher.
async fn reachable(hosts: Vec<(String, u16)>, resolve: Vec<(String, SocketAddr)>) -> bool {
    let tries = hosts.into_iter().map(|(host, port)| {
        let fixed = resolve
            .iter()
            .find(|(h, _)| *h == host)
            .map(|(_, a)| a.ip());
        async move {
            let connect = async {
                match fixed {
                    Some(ip) => TcpStream::connect((ip, port)).await,
                    None => TcpStream::connect((host.as_str(), port)).await,
                }
            };
            matches!(
                tokio::time::timeout(Duration::from_secs(5), connect).await,
                Ok(Ok(_))
            )
        }
    });
    let mut tries: JoinSet<bool> = tries.collect();
    while let Some(ok) = tries.join_next().await {
        if ok.unwrap_or(false) {
            return true;
        }
    }
    false
}

// -----------------------------------------------------------------------------

/// Crawl until the budget is spent, nothing is left to fetch, or `shutdown` completes (then
/// fetches in flight get `grace` to finish). Writes `pages.jsonl`, WARC files and `report.json`
/// into `out_dir`, which must not hold an earlier crawl, unless `cfg.resume` is set to carry it
/// on. A store failure ends the crawl with the store's error.
pub async fn run(cfg: CrawlConfig, shutdown: impl Future<Output = ()>) -> Result<Report, BoxError> {
    Ok(crawl(cfg, None, shutdown).await?.report())
}

// -----------------------------------------------------------------------------

/// One worker's part of a crawl: only the sites it owns, seeds included. URLs on other sites go
/// to their owners, and it ends when `worker.orders` says so. `cfg` holds this worker's share of
/// the budget, the slots and the rate, and its own `out_dir`.
pub async fn run_worker(cfg: CrawlConfig, worker: Worker) -> Result<Totals, BoxError> {
    crawl(cfg, Some(worker), std::future::pending()).await
}

// -----------------------------------------------------------------------------

async fn crawl(
    cfg: CrawlConfig,
    worker: Option<Worker>,
    shutdown: impl Future<Output = ()>,
) -> Result<Totals, BoxError> {
    validate(&cfg)?;
    // Loaded before anything is written, so a broken model stops the crawl before it starts.
    let guesser = match &cfg.guesser {
        Some(dir) => Some(Arc::new(
            Guesser::load(dir).map_err(|e| format!("link guesser: {e}"))?,
        )),
        None => None,
    };
    // Started before anything is written too: without a browser the crawl stops here.
    let renderer = match cfg.render {
        0 => None,
        tabs => Some(Renderer::start(tabs, &cfg.user_agent, render::LIMIT).await?),
    };
    let (mut mesh, mut orders) = worker.map(|w| (w.mesh, w.orders)).unzip();
    if cfg.out_dir.join("worker-0").exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
    }
    let saved = match cfg.resume {
        true => checkpoint::load(&cfg.out_dir)?.state,
        false => None,
    };
    let started = Instant::now();
    let fetcher = Fetcher::new(&FetchConfig {
        user_agent: cfg.user_agent.clone(),
        connect_timeout: CONNECT_TIMEOUT,
        timeout: TIMEOUT,
        max_body: cfg.max_body,
        resolve: cfg.resolve.clone(),
    })?;
    let urls = cfg.out_dir.join(URLS);
    let polite = FrontierConfig {
        min_delay: cfg.min_delay,
        delay_factor: cfg.delay_factor,
        per_host_cap: cfg.per_host_cap,
        max_backoff: MAX_BACKOFF,
        max_host_failures: MAX_HOST_FAILURES,
        robots_retry: cfg.robots_retry,
        max_robots_attempts: MAX_ROBOTS_ATTEMPTS,
        explore: cfg.explore,
    };
    let now = Instant::now();
    // `spent` is the budget used by the page fetches that are over.
    let (store, mut frontier, mut tally, mut spent, before);
    if let Some(s) = saved {
        // The frontier first: its file is locked while another process is at this crawl.
        let away = Duration::from_millis(unix_ms().saturating_sub(s.saved_at));
        frontier = Frontier::restore(polite, &urls, &s.frontier, away, now)?;
        store = Store::resume(&cfg.out_dir, cfg.warc_rotate_at, &s.store)?;
        // Of the run that was stopped; this one writes its own.
        checkpoint::gone(std::fs::remove_file(cfg.out_dir.join("report.json")))?;
        (tally, spent, before) = (s.tally, s.spent, s.usage);
    } else {
        store = Store::open(&cfg.out_dir, cfg.warc_rotate_at)?;
        frontier = Frontier::new(polite, Journal::create(&urls)?);
        for seed in &cfg.seeds {
            if mesh.as_ref().is_none_or(|m| m.owns(seed)) {
                frontier.push(UrlEntry::seed(seed.clone()), now);
            }
        }
        (tally, spent, before) = (Tally::default(), 0, Usage::default());
    }
    let (store_tx, store_rx) = mpsc::channel(CHANNEL);
    let store_thread = store::spawn(store, store_rx);

    // Parse pool: one thread per core (shared out between workers), with one job queue. The
    // queue is only as deep as the pool; past that, fetch tasks wait (backpressure).
    let workers = mesh.as_ref().map_or(1, Mesh::workers);
    let parsers = cores_each(workers);
    let (parse_tx, parse_rx) = mpsc::channel(parsers);
    let parse_rx = Arc::new(Mutex::new(parse_rx));
    let pool = (0..parsers)
        .map(|i| {
            let (jobs, guesser) = (parse_rx.clone(), guesser.clone());
            thread::Builder::new()
                .name(format!("parse-{i}"))
                .spawn(move || parse_worker(&jobs, guesser.as_deref()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (budget_tx, mut budget_rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(Ctx {
        fetcher,
        robots_agent: cfg.robots_agent.clone(),
        parse_tx,
        renderer,
        max_body: cfg.max_body,
        budget_tx,
    });

    let mut inflight = JoinSet::new();
    // The budget held by the page fetches in flight: one each, and one more for a render.
    let mut running = 0u64;
    let mut net = NetWatch::new(cfg.outage_pause, now);
    // A running probe of a network that is down.
    let mut probe: Option<JoinHandle<bool>> = None;
    // With `max_rate`, when the next fetch may start.
    let mut next_start = now;
    // The grace deadline, once the shutdown signal has fired, and whether it has passed.
    let mut stop_at: Option<Instant> = None;
    let mut abandoned = false;
    // Whether to end once idle. A worker waits for the coordinator to say so.
    let mut finish = mesh.is_none();
    // The coordinator's last poll.
    let mut poll = 0;
    // The connection to another worker broke: URLs may be missing, so this worker can't end well.
    let mut lost: Option<String> = None;
    // Since when a slot has been free but no host allowed (the cost of politeness).
    let mut blocked_since: Option<Instant> = None;
    let mut fatal: Option<BoxError> = None;
    let mut progress = tokio::time::interval(PROGRESS_EVERY);
    progress.set_missed_tick_behavior(MissedTickBehavior::Delay);
    progress.reset(); // the first tick would fire at once
    // This one does, so there is a save from the start.
    let mut saves = tokio::time::interval(cfg.save_every);
    saves.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // What to send the store to save the crawl as it is now.
    let save = |frontier: &mut Frontier, tally: &Tally, spent: u64| -> std::io::Result<ToStore> {
        let (frontier, urls) = frontier.save(Instant::now())?;
        let mut save = Checkpoint {
            config: CrawlConfig {
                progress: None,
                ..cfg.clone()
            },
            workers,
            state: None,
        };
        let state = State {
            saved_at: unix_ms(),
            spent,
            usage: before.and_now(started),
            tally: tally.clone(),
            frontier,
            store: Mark::default(),
        };
        Ok(ToStore::Save(Box::new(move |store| {
            urls.sync_data()?;
            save.state = Some(State { store, ..state });
            checkpoint::write(&save.config.out_dir, &save)
        })))
    };
    let mut shutdown = pin!(shutdown);

    loop {
        // Fill the free slots with whatever the frontier allows now.
        let mut wake = None;
        // A wait that isn't politeness: the network is down, or `max_rate`.
        let mut hold = None;
        while stop_at.is_none() && inflight.len() < cfg.concurrency && spent + running < cfg.budget
        {
            let now = Instant::now();
            if net.down() {
                break; // nothing starts until a probe gets through
            }
            if cfg.max_rate.is_some() && next_start > now {
                hold = Some(next_start);
                break;
            }
            match frontier.next(now) {
                Next::Job(job) => {
                    // A render of the page waits as long as the site's next fetch would.
                    let wait = match &job {
                        Job::Page { host, .. } => frontier.delay(*host),
                        Job::Robots { .. } => Duration::ZERO,
                    };
                    running += u64::from(matches!(job, Job::Page { .. }));
                    if let Some(rate) = cfg.max_rate {
                        next_start = next_start.max(now) + Duration::from_secs_f64(1.0 / rate);
                    }
                    inflight.spawn(fetch(ctx.clone(), job, net.outages, wait));
                }
                Next::WaitUntil(t) => {
                    wake = Some(t);
                    break;
                }
                Next::Idle | Next::Done => break,
            }
        }
        // Before anything is concluded from what the frontier says: it can't read its URLs.
        if let Err(e) = frontier.check() {
            fatal = Some(e.into());
            break;
        }
        let now = Instant::now();
        if let Some(t) = blocked_since.take() {
            tally.idle_slot += now - t;
        }
        if wake.is_some() {
            blocked_since = Some(now);
        }
        let idle =
            inflight.is_empty() && (stop_at.is_some() || spent >= cfg.budget || frontier.is_done());
        if idle && finish {
            break;
        }

        if net.down() && probe.is_none() && stop_at.is_none() {
            if now >= net.probe_at {
                let hosts = net.recent.iter().cloned().collect();
                probe = Some(tokio::spawn(reachable(hosts, cfg.resolve.clone())));
            } else {
                hold = Some(net.probe_at);
            }
        }
        let timer = match (stop_at, wake, hold) {
            (Some(t), _, _) => (!abandoned).then_some(t),
            (None, Some(a), Some(b)) => Some(a.min(b)),
            (None, a, b) => a.or(b),
        };
        let (mut show, mut save_now) = (false, false);
        tokio::select! {
            Some(done) = inflight.join_next() => match done {
                Ok(done) => {
                    running -= done.budget();
                    let output = on_done(done, &mut frontier, &mut net, &mut mesh, &mut tally, &mut spent);
                    // If the store thread has failed, its error is returned below.
                    if let Some(row) = output && store_tx.send(ToStore::Page(row)).await.is_err() {
                        break;
                    }
                }
                Err(e) if e.is_cancelled() => {} // abandoned below
                // A fetch task panicked: a bug, not a per-URL error.
                Err(e) => {
                    fatal = Some(e.into());
                    break;
                }
            },
            // A render costs one more of the budget, given only if it has one left.
            Some(ask) = budget_rx.recv() => {
                let given = spent + running < cfg.budget;
                if ask.send(given).is_ok() {
                    running += u64::from(given);
                }
            }
            up = async { probe.as_mut().unwrap().await }, if probe.is_some() => {
                probe = None;
                net.probed(up.unwrap_or(false), Instant::now(), &mut tally);
            }
            event = async { mesh.as_mut().unwrap().recv().await }, if mesh.is_some() => match event {
                Event::Urls(urls) => {
                    let now = Instant::now();
                    for url in urls {
                        frontier.push(url, now);
                    }
                }
                // At the end the others leave one by one; before that, it's a failure.
                Event::Lost(why) if !finish => {
                    lost = Some(why);
                    stop_at = stop_at.or(Some(Instant::now() + cfg.grace));
                    finish = true;
                }
                Event::Lost(_) => {}
            },
            order = async { orders.as_mut().unwrap().recv().await }, if orders.is_some() => match order {
                Some(Order::Poll(n)) => {
                    poll = n;
                    show = true;
                }
                Some(Order::Save) => save_now = true,
                Some(Order::Finish) => finish = true,
                Some(Order::Stop) => stop_at = stop_at.or(Some(Instant::now() + cfg.grace)),
                None => {
                    stop_at = stop_at.or(Some(Instant::now() + cfg.grace));
                    finish = true;
                    orders = None;
                }
            },
            () = store_tx.closed() => break,
            () = sleep_until(timer.unwrap_or(now).into()), if timer.is_some() => {
                if stop_at.is_some() {
                    abandoned = true; // grace is over
                    if mesh.is_none() {
                        break;
                    }
                    inflight.abort_all(); // a worker goes on serving the others
                }
            }
            () = &mut shutdown, if stop_at.is_none() => stop_at = Some(Instant::now() + cfg.grace),
            // Workers answer polls instead.
            _ = progress.tick(), if cfg.progress.is_some() && mesh.is_none() => show = true,
            // And save when they are told.
            _ = saves.tick(), if mesh.is_none() => save_now = true,
        }
        if save_now {
            match save(&mut frontier, &tally, spent) {
                Ok(save) => {
                    if store_tx.send(save).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    fatal = Some(e.into());
                    break;
                }
            }
        }
        if show && let Some(tx) = &cfg.progress {
            let (stopping, paused) = (stop_at.is_some(), net.down());
            let snap = tally.progress(
                before.wall + started.elapsed(),
                inflight.len(),
                frontier.stats(),
                stopping,
                paused,
            );
            let links = mesh.as_ref().map_or(Links::default(), |m| Links {
                idle,
                sent: m.sent,
                received: m.received,
                poll,
            });
            tx.send_replace(Progress { links, ..snap });
        }
    }
    if let Some(t) = blocked_since {
        tally.idle_slot += t.elapsed();
    }
    if let Some(p) = probe {
        p.abort();
    }
    if let Some(since) = net.down_since {
        tally.outage += since.elapsed();
    }
    // Fetching is over; say so while the parse pool and the store finish writing.
    if let Some(tx) = &cfg.progress {
        let stopping = stop_at.is_some();
        let snap = tally.progress(
            before.wall + started.elapsed(),
            inflight.len(),
            frontier.stats(),
            stopping,
            false,
        );
        tx.send_replace(Progress {
            saving: true,
            ..snap
        });
    }

    // Teardown: cancel what is still fetching (only after the grace period or an error), which
    // ends the parse pool, then close the store.
    inflight.shutdown().await;
    drop(ctx);
    let stopped = stop_at.is_some();
    if stopped && mesh.is_none() && fatal.is_none() {
        match save(&mut frontier, &tally, spent) {
            // If the store has failed, its error is returned below.
            Ok(save) => drop(store_tx.send(save).await),
            Err(e) => fatal = Some(e.into()),
        }
    }
    drop(store_tx);
    let stored = tokio::task::spawn_blocking(move || {
        for worker in pool {
            let _ = worker.join(); // a parse panic is caught per page
        }
        store_thread.join()
    })
    .await?;
    let summary = stored.map_err(|_| "the store thread panicked")??;
    if let Some(e) = fatal {
        return Err(e);
    }
    let Usage {
        wall,
        cpu_secs,
        peak_rss_mb,
    } = before.and_now(started);
    let totals = Totals {
        wall,
        cpu_secs,
        peak_rss_mb,
        ..tally.totals(wall, frontier.stats(), summary)
    };
    let index = mesh.as_ref().map(Mesh::index);
    write_report(&cfg, workers, index, &totals.clone().report())?;
    if !stopped && mesh.is_none() {
        checkpoint::remove(&cfg.out_dir)?; // the coordinator does it for its workers
    }
    match lost {
        Some(why) => Err(why.into()),
        None => Ok(totals),
    }
}

// -----------------------------------------------------------------------------

/// Each worker's share of the CPU cores, at least one.
pub(crate) fn cores_each(workers: usize) -> usize {
    (thread::available_parallelism().map_or(1, NonZero::get) / workers).max(1)
}

// -----------------------------------------------------------------------------

/// Settings that would hang the crawl or panic deep inside it are refused up front.
pub(crate) fn validate(cfg: &CrawlConfig) -> Result<(), BoxError> {
    if cfg.concurrency == 0 {
        return Err("concurrency must be at least 1".into());
    }
    if !(0.0..=1000.0).contains(&cfg.delay_factor) {
        return Err("delay_factor must be between 0 and 1000".into());
    }
    let too_long = |d: Duration| d > DAY;
    if [cfg.min_delay, cfg.robots_retry, cfg.grace, cfg.outage_pause]
        .into_iter()
        .any(too_long)
    {
        return Err("min_delay, robots_retry, grace and outage_pause must be at most 24 h".into());
    }
    if !(Duration::from_millis(1)..=DAY).contains(&cfg.save_every) {
        return Err("save_every must be between 1 ms and 24 h".into());
    }
    if cfg.max_rate.is_some_and(|r| !(0.001..=1e6).contains(&r)) {
        return Err("max_rate must be between 0.001 and 1,000,000 fetches a second".into());
    }
    if !(0.0..=1.0).contains(&cfg.explore) {
        return Err("explore must be between 0 and 1".into());
    }
    if cfg.render > MAX_RENDER_TABS {
        return Err(format!("render must be at most {MAX_RENDER_TABS} tabs").into());
    }
    Ok(())
}

// -----------------------------------------------------------------------------

/// Seed URLs from a seeds file: one URL per line, normalized. Blank lines and `#` comments are
/// skipped, and a comment may follow the URL. Every other line gives a warning instead.
pub fn parse_seeds(text: &str) -> (Vec<Url>, Vec<String>) {
    let (mut seeds, mut warnings) = (Vec::new(), Vec::new());
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let mut words = line.split_whitespace();
        let Some(first) = words.next().filter(|w| !w.starts_with('#')) else {
            continue;
        };
        let url = Url::parse(first).ok().and_then(|u| normalize(&u, first));
        match url {
            Some(url) if words.next().is_none_or(|w| w.starts_with('#')) => seeds.push(url),
            _ => {
                // A pasted binary or minified file mustn't flood the terminal.
                let line = line.trim();
                let shown: String = line.chars().take(100).collect();
                let more = if shown.len() < line.len() { "…" } else { "" };
                warnings.push(format!(
                    "line {}: skipped, not one http(s) URL: {shown}{more}",
                    i + 1
                ));
            }
        }
    }
    (seeds, warnings)
}

// -----------------------------------------------------------------------------

/// The User-Agent `McCrawl/0.1 (+contact)`, which tells site owners who runs the crawl. The
/// contact must be an http(s) URL or an email address, in plain ASCII.
pub fn user_agent(contact: &str) -> Result<String, BoxError> {
    // Parentheses or a backslash would end or escape the User-Agent comment early.
    let printable = contact
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b"()\\".contains(&b));
    // An http(s) URL always has a host: the parser refuses one without.
    let url = Url::parse(contact).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    let email = contact.split_once('@').is_some_and(|(user, domain)| {
        !user.is_empty()
            && !domain.contains('@')
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
    });
    if contact.len() > 256 || !printable || !(url || email) {
        return Err(
            "the contact must be an http(s) URL or an email address in plain ASCII, \
             e.g. https://example.com/crawler or crawler@example.com"
                .into(),
        );
    }
    Ok(format!("McCrawl/0.1 (+{contact})"))
}

// -----------------------------------------------------------------------------

async fn fetch(ctx: Arc<Ctx>, job: Job, started: u32, wait: Duration) -> Done {
    let (host, entry) = match job {
        Job::Robots { host, url } => {
            let result = ctx.fetcher.fetch_robots(&url).await.map(|r| {
                let rules = RobotsRules::from_response(r.status, &r.body, &ctx.robots_agent);
                (rules, r.elapsed)
            });
            return Done::Robots {
                host,
                url,
                result,
                started,
            };
        }
        Job::Page { host, entry } => (host, entry),
    };
    let result = ctx.fetcher.fetch_page(&entry.url).await;
    let fetched_at = unix_ms();
    let mut render = false;
    let (result, output) = match result {
        Ok(mut resp) => {
            let meta = Meta {
                status: resp.status,
                elapsed: resp.elapsed,
                retry_after: resp.retry_after,
                location: resp.location.take(),
                bytes: resp.body.len() as u64,
                is_html: resp.is_html,
            };
            let plain = PageRecord {
                status: Some(resp.status),
                content_type: resp.content_type.clone(),
                bytes: meta.bytes,
                truncated: resp.truncated,
                // Turned away: a bot check, whatever the page says (it isn't read).
                bot_check: resp.status == 403,
                ..record(&entry, fetched_at)
            };
            let output = if resp.is_html && (200..300).contains(&resp.status) {
                let may_render = ctx.renderer.is_some();
                let download = Html::Download { may_render };
                let mut answer = read(&ctx, &entry, resp, fetched_at, download).await;
                // Where the page's script sent the browser, if it left the page.
                let mut moved = None;
                if let Some(Answer::Shell(resp)) = answer {
                    let renderer = ctx.renderer.as_ref().expect("only with rendering on");
                    let html;
                    (html, render, moved) = render_shell(&ctx, renderer, &entry.url, wait).await;
                    answer = read(&ctx, &entry, resp, fetched_at, html).await;
                }
                match answer {
                    Some(Answer::Page(mut output)) => {
                        // Followed like a redirect, as a meta refresh is.
                        if let Some(to) = moved {
                            output.refresh = Some(to);
                        }
                        *output
                    }
                    // No answer: the parser panicked on this page (the panic hook has logged it). A
                    // shell only comes back the first time.
                    Some(Answer::Shell(_)) | None => {
                        let error = Some("the parser crashed on this page".into());
                        row(PageRecord { error, ..plain })
                    }
                }
            } else {
                row(plain)
            };
            (Ok(meta), output)
        }
        Err(e) => {
            let record = PageRecord {
                error: Some(e.to_string()),
                ..record(&entry, fetched_at)
            };
            (Err(e), row(record))
        }
    };
    Done::Page {
        host,
        entry,
        result,
        output: Box::new(output),
        started,
        render,
    }
}

// -----------------------------------------------------------------------------

/// Has the parse pool read a page. `None`: the parser panicked on it.
async fn read(
    ctx: &Ctx,
    entry: &UrlEntry,
    resp: FetchResponse,
    fetched_at: u64,
    html: Html,
) -> Option<Answer> {
    let (reply, answer) = oneshot::channel();
    let job = ParseJob {
        entry: entry.clone(),
        resp,
        fetched_at,
        html,
        reply,
    };
    // Backpressure: while the parse pool is behind, wait here, slot held.
    let _ = ctx.parse_tx.send(job).await;
    answer.await.ok()
}

// -----------------------------------------------------------------------------

/// Renders a shell if the budget has one more fetch for it: what the parse pool reads then,
/// whether the budget was used, and where the page's script sent the browser if it left the page.
/// The fetch task holds the site meanwhile, so it waits its usual time again afterwards.
async fn render_shell(
    ctx: &Ctx,
    renderer: &Renderer,
    url: &Url,
    wait: Duration,
) -> (Html, bool, Option<Url>) {
    let (ask, given) = oneshot::channel();
    let _ = ctx.budget_tx.send(ask);
    if !given.await.unwrap_or(false) {
        return (Html::Download { may_render: false }, false, None);
    }
    // A second visit to the site: it waits as long as the next fetch from it would.
    sleep(wait).await;
    match renderer.render(url).await {
        Err(e) => (Html::RenderFailed(e), true, None),
        // Not the page: the download is kept.
        Ok(page) if page.status.is_some_and(|s| !(200..300).contains(&s)) => {
            let status = page.status.unwrap_or_default();
            let error = format!("render: the site answered {status}");
            let html = match status {
                403 | 429 | 503 => Html::Checked(error),
                _ => Html::RenderFailed(error),
            };
            (html, true, None)
        }
        Ok(page) => match normalize(url, page.url.as_str()) {
            Some(to) if to == *url => {
                let mut html = page.html;
                html.truncate(html.floor_char_boundary(ctx.max_body));
                (Html::Rendered(html), true, None)
            }
            // Its script sent the browser on: the download is kept.
            to => (Html::Download { may_render: false }, true, to),
        },
    }
}

// -----------------------------------------------------------------------------

/// Politeness, retries, redirects, links and the outage watch for one finished fetch. Returns
/// the row to store, if it was a page.
fn on_done(
    done: Done,
    frontier: &mut Frontier,
    net: &mut NetWatch,
    mesh: &mut Option<Mesh>,
    tally: &mut Tally,
    spent: &mut u64,
) -> Option<StoreMsg> {
    let now = Instant::now();
    // No response at all: a timeout or a failed connection (DNS, refused, TLS).
    let unanswered = |e: &FetchError| e.retryable();
    let budget = done.budget();
    let (host, entry, result, mut output) = match done {
        Done::Robots {
            host,
            url,
            result,
            started,
        } => {
            tally.robots_fetches += 1;
            let answered = !result.as_ref().is_err_and(unanswered);
            if answered {
                net.answered_by(&url, false);
            }
            if net.finish(started, answered, false, now, tally) {
                tally.excused += 1;
                frontier.release(host, now);
                return None;
            }
            // Unreachable (RFC 9309): fetch nothing from the host until a retry succeeds.
            let (rules, elapsed) = result.unwrap_or((RobotsRules::Unreachable, Duration::ZERO));
            frontier.complete_robots(host, rules, elapsed, now);
            return None;
        }
        Done::Page {
            host,
            entry,
            result,
            output,
            started,
            render: _,
        } => {
            let answered = !result.as_ref().is_err_and(unanswered);
            if answered {
                net.answered_by(&entry.url, true);
            }
            if net.finish(started, answered, true, now, tally) {
                // Caught in an outage: as if it never started, apart from its error row.
                if let Err(e) = &result {
                    *tally.errors.entry(e.kind().into()).or_default() += 1;
                }
                tally.excused += 1;
                frontier.release(host, now);
                return Some(output.row);
            }
            (host, entry, result, output)
        }
    };
    *spent += budget;
    tally.retries += u64::from(entry.retries > 0);
    let (retry, redirect) = match result {
        Err(e) => {
            *tally.errors.entry(e.kind().into()).or_default() += 1;
            frontier.complete_page(host, Outcome::NetworkError, now);
            (e.retryable(), None)
        }
        Ok(m) => {
            tally.page(m.status, m.bytes, m.elapsed);
            let success = (200..300).contains(&m.status);
            tally.non_html += u64::from(success && !m.is_html);
            tally.rendered += u64::from(output.row.record.rendered);
            tally.bot_checks += u64::from(output.check);
            let server_error = (500..600).contains(&m.status);
            let elapsed = m.elapsed;
            let outcome = match m.status {
                429 | 503 => Outcome::RateLimited {
                    elapsed,
                    retry_after: m.retry_after,
                },
                _ if server_error => Outcome::ServerError { elapsed },
                _ if output.check => Outcome::Check { elapsed },
                _ => Outcome::Ok { elapsed },
            };
            frontier.complete_page(host, outcome, now);
            let redirect = (300..400).contains(&m.status).then_some(m.location);
            let target = redirect.flatten().and_then(|l| normalize(&entry.url, &l));
            // A page that moves on by meta refresh (only 2xx pages are parsed) is one too.
            let target = target.or(output.refresh.take());
            (m.status == 429 || server_error, target)
        }
    };
    if retry && entry.retries < MAX_RETRIES {
        let retries = entry.retries + 1;
        frontier.requeue(UrlEntry { retries, ..entry }, now);
    } else if let Some(url) = redirect
        && entry.redirect_hops < MAX_REDIRECT_HOPS
    {
        // Same depth, priority and parent: the redirect stands in for the link that led to it.
        let hops = entry.redirect_hops + 1;
        let next = UrlEntry {
            url,
            retries: 0,
            redirect_hops: hops,
            ..entry
        };
        let queued = match mesh {
            Some(mesh) if !mesh.owns(&next.url) => {
                mesh.route(vec![next]);
                true // its owner may have seen it; this worker can't know
            }
            _ => frontier.push(next, now),
        };
        tally.redirects += u64::from(queued);
    }
    let mine = match mesh {
        Some(mesh) => mesh.route(output.links),
        None => output.links,
    };
    for link in mine {
        frontier.push(link, now);
    }
    Some(output.row)
}

// -----------------------------------------------------------------------------

fn parse_worker(jobs: &Mutex<mpsc::Receiver<ParseJob>>, guesser: Option<&Guesser>) {
    loop {
        // The lock is held only while waiting for the next job.
        let Some(job) = jobs.lock().unwrap().blocking_recv() else {
            return;
        };
        // A panic drops `reply`, which tells the fetch task.
        let _ = catch_unwind(AssertUnwindSafe(|| parse_page(job, guesser)));
    }
}

// -----------------------------------------------------------------------------

/// Parses one page and answers with its row, WARC record included, and the links to follow,
/// queued by the guesser's chance if there is one, else by depth. Or, if it may be rendered and is
/// a shell, answers with the download, unread.
fn parse_page(job: ParseJob, guesser: Option<&Guesser>) {
    let ParseJob {
        entry,
        resp,
        fetched_at,
        mut html,
        reply,
    } = job;
    let shown = match &html {
        Html::Rendered(page) => Some(parse(&entry.url, page.as_bytes())),
        _ => None,
    };
    // The browser was shown a bot check instead of the page: the download is kept.
    if let (Some(seen), Html::Rendered(page)) = (&shown, &html)
        && is_check(&seen.title, &seen.text, page.as_bytes())
    {
        html = Html::Checked("render: the site answered with a bot check".into());
    }
    let (body, render_error) = match &html {
        Html::Rendered(page) => (page.as_bytes(), None),
        Html::RenderFailed(e) | Html::Checked(e) => (&resp.body[..], Some(e.clone())),
        Html::Download { .. } => (&resp.body[..], None),
    };
    let page = match shown {
        Some(seen) if matches!(html, Html::Rendered(_)) => seen,
        _ => parse(&entry.url, body),
    };
    let check = matches!(html, Html::Checked(_)) || is_check(&page.title, &page.text, body);
    // A bot check is never rendered: a browser might get past it.
    if matches!(html, Html::Download { may_render: true }) && !check && is_shell(&page.text, body) {
        let _ = reply.send(Answer::Shell(resp)); // an abandoned fetch isn't listening
        return;
    }
    let refresh = page
        .refresh
        .filter(|(delay, _)| *delay <= MAX_REFRESH_DELAY)
        .map(|(_, url)| url);
    let links = if page.nofollow || check {
        Vec::new()
    } else {
        let parent: Arc<str> = Arc::from(entry.url.as_str());
        page.links
            .iter()
            .filter(|l| !l.nofollow)
            .map(|l| {
                let mut child = UrlEntry::child(l.url.clone(), &entry, parent.clone());
                if let Some(g) = guesser {
                    child.priority =
                        guesser::priority(g.score(&entry.url, &l.url, &l.anchor, false));
                }
                child
            })
            .collect()
    };
    // Of what was read: shells of one site are often the same download.
    let (fingerprint, hash) = (simhash(&page.text), body_hash(body));
    let row = StoreMsg::archived(
        PageRecord {
            status: Some(resp.status),
            content_type: resp.content_type,
            bytes: resp.body.len() as u64,
            truncated: resp.truncated,
            title: page.title,
            text: page.text,
            canonical: page.canonical.map(String::from),
            noindex: page.noindex,
            links: page
                .links
                .into_iter()
                .map(|l| LinkOut {
                    url: l.url.into(),
                    anchor: l.anchor,
                    nofollow: l.nofollow,
                })
                .collect(),
            rendered: matches!(html, Html::Rendered(_)),
            render_error,
            bot_check: check,
            ..record(&entry, fetched_at)
        },
        Some(fingerprint),
        Some(hash),
        &WarcPayload {
            http_head: resp.http_head,
            body: resp.body,
            truncated: resp.truncated,
            rendered: match html {
                Html::Rendered(page) => Some(page),
                _ => None,
            },
        },
    );
    let _ = reply.send(Answer::Page(Box::new(Output {
        row,
        links,
        refresh,
        check,
    }))); // an abandoned fetch isn't listening
}

// -----------------------------------------------------------------------------

/// The fields every row has, whatever happened to the fetch.
fn record(entry: &UrlEntry, fetched_at: u64) -> PageRecord {
    PageRecord {
        url: entry.url.to_string(),
        host: host_key(&entry.url).unwrap_or_default().to_owned(),
        depth: entry.depth,
        parent_url: entry.parent.as_deref().map(str::to_owned),
        priority: entry.priority,
        fetched_at,
        ..PageRecord::default()
    }
}

// -----------------------------------------------------------------------------

/// A row with nothing to archive or fingerprint: an error, a non-2xx or a non-HTML response.
fn row(record: PageRecord) -> Output {
    let check = record.bot_check;
    let row = StoreMsg {
        record,
        simhash: None,
        body_hash: None,
        warc: None,
    };
    let links = Vec::new();
    Output {
        row,
        links,
        refresh: None,
        check,
    }
}

// -----------------------------------------------------------------------------

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// -----------------------------------------------------------------------------

/// `report.json`: the report plus the settings it ran with. Never overwrites a file. `worker`
/// is the worker it is about, if not the whole crawl.
pub(crate) fn write_report(
    cfg: &CrawlConfig,
    workers: usize,
    worker: Option<usize>,
    report: &Report,
) -> Result<(), BoxError> {
    let mut json = serde_json::to_value(report)?;
    json["config"] = serde_json::json!({
        "seeds": cfg.seeds.len(),
        "budget": cfg.budget,
        "concurrency": cfg.concurrency,
        "per_host_cap": cfg.per_host_cap,
        "min_delay_secs": cfg.min_delay.as_secs_f64(),
        "delay_factor": cfg.delay_factor,
        "user_agent": cfg.user_agent,
        "robots_agent": cfg.robots_agent,
        "max_body": cfg.max_body,
        "robots_retry_secs": cfg.robots_retry.as_secs_f64(),
        "grace_secs": cfg.grace.as_secs_f64(),
        "warc_rotate_at": cfg.warc_rotate_at,
        "max_rate": cfg.max_rate,
        "outage_pause_secs": cfg.outage_pause.as_secs_f64(),
        "save_every_secs": cfg.save_every.as_secs_f64(),
        "guesser": cfg.guesser,
        "explore": cfg.explore,
        "render": cfg.render,
        "parse_workers": cores_each(workers),
        "workers": workers,
        "worker": worker,
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(cfg.out_dir.join("report.json"))?;
    file.write_all(&serde_json::to_vec_pretty(&json)?)?;
    Ok(())
}
