//! The crawl frontier: per-host URL queues behind a two-heap politeness scheduler.
//!
//! - `waiting`: min-heap of hosts by `next_allowed`, i.e. *when* a host may be contacted.
//! - `ready`: max-heap of hosts allowed now, by their best URL's priority, i.e. *which* host is worth most.
//!
//! Each host is in at most one of {waiting, ready, in flight}, so at most one request per host is
//! ever outstanding. Time is passed in as `now`, never read inside, which makes every timing rule
//! unit-testable without sleeping. The URLs themselves are on disk (`journal`).

use crate::dedup::SeenSet;
use crate::journal::{Journal, Place};
use crate::robots::{RobotsRules, robots_url};
use crate::urlnorm::host_key;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;
use xxhash_rust::xxh3::xxh3_64_with_seed;

/// robots.txt rules are refetched after this long.
const ROBOTS_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// No server-requested wait (Retry-After) is honored beyond this; also keeps `Instant` math from overflowing.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Backoff multiplier ceiling (2^10).
const MAX_BACKOFF_FACTOR: u32 = 1024;
/// The priority of a link picked at random (`FrontierConfig::explore`), its redirects and retries
/// included. Above every other, so it is fetched soon whatever its site is worth. Nothing else
/// has it, which marks these pages in `pages.jsonl`.
pub const LOTTERY: i32 = 1;

pub type HostId = u32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlEntry {
    pub url: Url,
    pub depth: u16,
    /// Higher is fetched first. Sub-project 1 uses `-depth` (breadth-first).
    pub priority: i32,
    pub parent: Option<Arc<str>>,
    pub retries: u8,
    pub redirect_hops: u8,
}

// -----------------------------------------------------------------------------

impl UrlEntry {
    pub fn seed(url: Url) -> Self {
        Self {
            url,
            depth: 0,
            priority: 0,
            parent: None,
            retries: 0,
            redirect_hops: 0,
        }
    }

    // -------------------------------------------------------------------------

    pub fn child(url: Url, parent: &UrlEntry, parent_url: Arc<str>) -> Self {
        let depth = parent.depth.saturating_add(1);
        Self {
            depth,
            priority: -i32::from(depth),
            parent: Some(parent_url),
            ..Self::seed(url)
        }
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug)]
pub enum Job {
    Robots { host: HostId, url: Url },
    Page { host: HostId, entry: UrlEntry },
}

// -----------------------------------------------------------------------------

#[derive(Debug)]
pub enum Next {
    Job(Job),
    /// Nothing allowed yet; the earliest host becomes allowed at this time.
    WaitUntil(Instant),
    /// Nothing queued, but requests are in flight (their links may add more).
    Idle,
    /// Nothing queued and nothing in flight.
    Done,
}

// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Ok {
        elapsed: Duration,
    },
    /// 429 / 503: the server asked us to slow down.
    RateLimited {
        elapsed: Duration,
        retry_after: Option<Duration>,
    },
    ServerError {
        elapsed: Duration,
    },
    NetworkError,
    /// A bot check page instead of the page: the wait doubles, as for a 429, and it counts as a
    /// failure, so a site that keeps checking is dropped.
    Check {
        elapsed: Duration,
    },
}

// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FrontierConfig {
    pub min_delay: Duration,
    /// k in `delay = max(crawl_delay, min_delay, k × response_time) × backoff`.
    pub delay_factor: f64,
    pub per_host_cap: u32,
    pub max_backoff: Duration,
    pub max_host_failures: u32,
    pub robots_retry: Duration,
    pub max_robots_attempts: u32,
    /// The share of page fetches that goes to links picked at random, about; 0 for none.
    pub explore: f64,
}

// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrontierStats {
    pub hosts: usize,
    pub dead_hosts: usize,
    pub queued: usize,
    pub dropped_disallowed: u64,
    pub dropped_cap: u64,
    pub dropped_dead: u64,
}

// -----------------------------------------------------------------------------

/// A queued URL: where the URL file has it. Ordered best first: the highest priority, then the
/// oldest. Its 16 bytes are nearly all a waiting URL costs.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Queued {
    priority: i32,
    at: Reverse<u64>,
    len: u32,
}

// -----------------------------------------------------------------------------

impl Queued {
    fn new(entry: &UrlEntry, place: Place) -> Self {
        Self {
            priority: entry.priority,
            at: Reverse(place.at),
            len: place.len,
        }
    }

    // -------------------------------------------------------------------------

    fn place(&self) -> Place {
        Place {
            at: self.at.0,
            len: self.len,
        }
    }
}

// -----------------------------------------------------------------------------

struct Host {
    name: String,
    // ponytail: robots.txt comes from the first URL's origin; hosts mixing http/https or ports share it.
    robots_url: Url,
    queue: BinaryHeap<Queued>,
    /// `None` until robots.txt has been fetched successfully (or after it went unreachable).
    robots: Option<(RobotsRules, Instant)>,
    robots_attempts: u32,
    next_allowed: Instant,
    /// The wait after its last response, `Retry-After` aside.
    delay: Duration,
    backoff: u32,
    in_flight: bool,
    /// The page in flight, if it isn't robots.txt.
    page: Option<Queued>,
    /// In the waiting or ready heap.
    scheduled: bool,
    /// Its priority in the ready heap, if it is there.
    ready: Option<i32>,
    failures: u32,
    fetched: u32,
    dead: bool,
}

// -----------------------------------------------------------------------------

impl Host {
    fn new(name: String, robots_url: Url, now: Instant) -> Self {
        Self {
            name,
            robots_url,
            queue: BinaryHeap::new(),
            robots: None,
            robots_attempts: 0,
            next_allowed: now,
            delay: Duration::ZERO,
            backoff: 1,
            in_flight: false,
            page: None,
            scheduled: false,
            ready: None,
            failures: 0,
            fetched: 0,
            dead: false,
        }
    }

    // -------------------------------------------------------------------------

    /// Mark dead and drop the queue; returns how many URLs were dropped.
    fn kill(&mut self, urls: &mut Journal) -> u64 {
        self.dead = true;
        self.drop_queue(urls)
    }

    // -------------------------------------------------------------------------

    fn drop_queue(&mut self, urls: &mut Journal) -> u64 {
        let dropped = self.queue.len() as u64;
        self.queue.drain().for_each(|q| urls.done(q.at.0));
        dropped
    }
}

// -----------------------------------------------------------------------------

/// The host of `url`, added if it's new. `None` if `url` has no host.
fn host_id(
    hosts: &mut Vec<Host>,
    ids: &mut HashMap<String, HostId>,
    url: &Url,
    now: Instant,
) -> Option<HostId> {
    let name = host_key(url)?;
    if let Some(&id) = ids.get(name) {
        return Some(id);
    }
    let id = hosts.len() as HostId;
    hosts.push(Host::new(name.to_owned(), robots_url(url), now));
    ids.insert(name.to_owned(), id);
    Some(id)
}

// -----------------------------------------------------------------------------

/// The politeness formula's base: `max(crawl_delay, min_delay, k × response_time)`.
fn base_delay(cfg: &FrontierConfig, crawl_delay: Duration, elapsed: Duration) -> Duration {
    crawl_delay
        .max(cfg.min_delay)
        .max(elapsed.mul_f64(cfg.delay_factor))
}

// -----------------------------------------------------------------------------

/// The wait after a page: `max(base, min(base × backoff, max_backoff))`. The cap only limits the
/// backoff's extra wait; the site's own Crawl-delay is always honored in full.
fn host_delay(cfg: &FrontierConfig, h: &Host, elapsed: Duration) -> Duration {
    let crawl_delay = h.robots.as_ref().and_then(|(r, _)| r.crawl_delay());
    let base = base_delay(cfg, crawl_delay.unwrap_or_default(), elapsed);
    base.max((base * h.backoff).min(cfg.max_backoff))
}

// -----------------------------------------------------------------------------

/// What `Frontier::restore` needs besides the URL file. `now` becomes a wait: an `Instant` means
/// nothing to another process.
#[derive(Debug, Serialize, Deserialize)]
pub struct FrontierState {
    /// How much of the URL file belongs to this state.
    urls_len: u64,
    stats: FrontierStats,
    hosts: Vec<HostState>,
}

// -----------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct HostState {
    name: String,
    /// Until it may be contacted, in ms.
    wait_ms: u64,
    delay_ms: u64,
    backoff: u32,
    robots_attempts: u32,
    failures: u32,
    fetched: u32,
    dead: bool,
}

// -----------------------------------------------------------------------------

/// Rounded up, so a saved wait never gets shorter.
fn to_ms(d: Duration) -> u64 {
    d.as_nanos().div_ceil(1_000_000) as u64
}

// -----------------------------------------------------------------------------

pub struct Frontier {
    cfg: FrontierConfig,
    urls: Journal,
    hosts: Vec<Host>,
    ids: HashMap<String, HostId>,
    waiting: BinaryHeap<Reverse<(Instant, HostId)>>,
    /// A host that got a better URL while here is in it twice; only its `Host::ready` counts.
    ready: BinaryHeap<(i32, Reverse<u64>, HostId)>,
    seen: SeenSet,
    seq: u64,
    in_flight: usize,
    /// Page fetches started, less the ones given back.
    fetched: u64,
    /// Links picked at random so far, and the chance of the next new one: see `push`.
    won: u64,
    chance: f64,
    /// Only the `dropped_*` counters live here; the rest is computed in `stats()`.
    stats: FrontierStats,
}

// -----------------------------------------------------------------------------

// ponytail: one scheduler task owns this, so one core is the ceiling; past it, `--workers` splits
// the sites between processes by hash(host).
impl Frontier {
    pub fn new(cfg: FrontierConfig, urls: Journal) -> Self {
        Self {
            cfg,
            urls,
            hosts: Vec::new(),
            ids: HashMap::new(),
            waiting: BinaryHeap::new(),
            ready: BinaryHeap::new(),
            seen: SeenSet::default(),
            seq: 0,
            in_flight: 0,
            fetched: 0,
            won: 0,
            chance: 0.0,
            stats: FrontierStats::default(),
        }
    }

    // -------------------------------------------------------------------------

    /// Everything as of `now`, with the pages in flight back in their queues. The second part is
    /// the URL file, to be synced to disk before the state is.
    pub fn save(&mut self, now: Instant) -> io::Result<(FrontierState, File)> {
        let (urls_len, file) = self.urls.save()?;
        let hosts = self.hosts.iter().map(|h| HostState {
            name: h.name.clone(),
            wait_ms: to_ms(h.next_allowed.saturating_duration_since(now)),
            delay_ms: to_ms(h.delay),
            backoff: h.backoff,
            robots_attempts: h.robots_attempts,
            failures: h.failures,
            fetched: h.fetched - u32::from(h.page.is_some()),
            dead: h.dead,
        });
        let state = FrontierState {
            urls_len,
            stats: self.stats.clone(),
            hosts: hosts.collect(),
        };
        Ok((state, file))
    }

    // -------------------------------------------------------------------------

    /// The frontier `saved` that long ago (`away`), from its URL file, which is cut back to it.
    /// Every host waits for what is left of its wait, and at least its usual delay: it may have
    /// been contacted after the save, right before the crawl died. robots.txt is fetched again.
    pub fn restore(
        cfg: FrontierConfig,
        urls: &Path,
        saved: &FrontierState,
        away: Duration,
        now: Instant,
    ) -> io::Result<Self> {
        let mut hosts: Vec<Host> = Vec::new();
        let mut ids = HashMap::new();
        let mut seen = SeenSet::default();
        let mut done = HashSet::new();
        let mut won = 0;
        let queued = |place: Place, entry: UrlEntry| {
            seen.insert(&entry.url);
            // Once a link: not its retries and redirects.
            let picked = entry.priority == LOTTERY && entry.retries + entry.redirect_hops == 0;
            won += u64::from(picked);
            let id = host_id(&mut hosts, &mut ids, &entry.url, now);
            if let Some(id) = id {
                hosts[id as usize].queue.push(Queued::new(&entry, place));
            }
        };
        let urls = Journal::resume(urls, saved.urls_len, queued, |at| {
            done.insert(at);
        })?;
        let mut f = Self {
            hosts,
            ids,
            seen,
            fetched: saved.hosts.iter().map(|h| u64::from(h.fetched)).sum(),
            won,
            stats: saved.stats.clone(),
            ..Self::new(cfg, urls)
        };
        for s in &saved.hosts {
            let Some(&id) = f.ids.get(&s.name) else {
                let what = format!("the URL file has nothing from {}", s.name);
                return Err(io::Error::new(io::ErrorKind::InvalidData, what));
            };
            let h = &mut f.hosts[id as usize];
            h.delay = Duration::from_millis(s.delay_ms);
            let wait = Duration::from_millis(s.wait_ms).saturating_sub(away);
            let wait = wait.max(h.delay).max(f.cfg.min_delay).min(MAX_RETRY_AFTER);
            h.next_allowed = now + wait;
            h.backoff = s.backoff;
            h.robots_attempts = s.robots_attempts;
            h.failures = s.failures;
            h.fetched = s.fetched;
            h.dead = s.dead;
            h.queue.retain(|q| !done.contains(&q.at.0));
            f.schedule(id);
        }
        Ok(f)
    }

    // -------------------------------------------------------------------------

    /// An error from the URL file, after which nothing more can be queued or fetched.
    pub fn check(&self) -> io::Result<()> {
        self.urls.check()
    }

    // -------------------------------------------------------------------------

    /// Queue a newly discovered URL. `false` if it was seen before or has no host. With `explore`,
    /// a link may be picked at random to be fetched soon, whatever its priority. The chance doesn't
    /// depend on the link, so these are a fair sample of all links, unlike the ones the crawl
    /// chooses to fetch.
    pub fn push(&mut self, mut entry: UrlEntry, now: Instant) -> bool {
        if host_key(&entry.url).is_none() || !self.seen.insert(&entry.url) {
            return false;
        }
        // Not a seed, and not a redirect: it stands in for a link that had its chance.
        if entry.depth > 0 && entry.redirect_hops == 0 {
            let coin = xxh3_64_with_seed(entry.url.as_str().as_bytes(), self.seen.len() as u64);
            if (coin as f64 / u64::MAX as f64) < self.chance {
                entry.priority = LOTTERY;
                self.won += 1;
            }
        }
        self.enqueue(entry, now);
        true
    }

    // -------------------------------------------------------------------------

    /// Queue a retry of an already-seen URL (bypasses the seen-set).
    pub fn requeue(&mut self, entry: UrlEntry, now: Instant) {
        self.enqueue(entry, now);
    }

    // -------------------------------------------------------------------------

    pub fn next(&mut self, now: Instant) -> Next {
        // 1. Promote every host whose wait is over.
        while let Some(&Reverse((t, id))) = self.waiting.peek() {
            if t > now {
                break;
            }
            self.waiting.pop();
            let h = &mut self.hosts[id as usize];
            let best = h.queue.peek().map_or(i32::MIN, |q| q.priority);
            h.ready = Some(best);
            self.seq += 1;
            self.ready.push((best, Reverse(self.seq), id));
        }
        // 2. Serve the most valuable ready host that yields a job.
        while let Some((best, _, id)) = self.ready.pop() {
            if self.hosts[id as usize].ready != Some(best) {
                continue; // it moved up since, or was served
            }
            if let Some(job) = self.dispatch(id, now) {
                self.in_flight += 1;
                return Next::Job(job);
            }
        }
        // 3. Nothing allowed right now.
        match self.waiting.peek() {
            Some(&Reverse((t, _))) => Next::WaitUntil(t),
            None if self.in_flight > 0 => Next::Idle,
            None => Next::Done,
        }
    }

    // -------------------------------------------------------------------------

    pub fn is_done(&self) -> bool {
        self.in_flight == 0 && self.waiting.is_empty() && self.ready.is_empty()
    }

    // -------------------------------------------------------------------------

    /// Politeness after a page fetch:
    /// `delay = max(base, min(base × backoff, max_backoff))`, then at least `Retry-After`,
    /// where `base = max(crawl_delay, min_delay, k × response_time)`. The cap only limits the
    /// backoff's extra wait; the site's own Crawl-delay is always honored in full.
    pub fn complete_page(&mut self, host: HostId, outcome: Outcome, now: Instant) {
        self.in_flight -= 1;
        let h = &mut self.hosts[host as usize];
        h.in_flight = false;
        if let Some(page) = h.page.take() {
            self.urls.done(page.at.0);
        }
        let (elapsed, retry_after) = match outcome {
            Outcome::Ok { elapsed } => {
                h.failures = 0;
                h.backoff = (h.backoff / 2).max(1);
                (elapsed, None)
            }
            Outcome::RateLimited {
                elapsed,
                retry_after,
            } => {
                h.backoff = (h.backoff * 2).min(MAX_BACKOFF_FACTOR);
                (elapsed, retry_after)
            }
            Outcome::ServerError { elapsed } => {
                h.failures += 1;
                (elapsed, None)
            }
            Outcome::NetworkError => {
                h.failures += 1;
                (Duration::ZERO, None)
            }
            Outcome::Check { elapsed } => {
                h.failures += 1;
                h.backoff = (h.backoff * 2).min(MAX_BACKOFF_FACTOR);
                (elapsed, None)
            }
        };
        if h.failures >= self.cfg.max_host_failures {
            self.stats.dropped_dead += h.kill(&mut self.urls);
            return;
        }
        let retry_after = retry_after.unwrap_or_default().min(MAX_RETRY_AFTER);
        h.delay = host_delay(&self.cfg, h, elapsed);
        h.next_allowed = now + h.delay.max(retry_after);
        self.schedule(host);
    }

    // -------------------------------------------------------------------------

    /// Gives back a job the crawler abandoned because its own network was down: no failure,
    /// backoff or robots attempt is counted, and a page goes back to its place in the queue
    /// without counting toward the per-host cap. The host's usual delay still applies before it
    /// is contacted again.
    pub fn release(&mut self, host: HostId, now: Instant) {
        self.in_flight -= 1;
        let h = &mut self.hosts[host as usize];
        h.in_flight = false;
        h.delay = host_delay(&self.cfg, h, Duration::ZERO);
        h.next_allowed = now + h.delay;
        if let Some(page) = h.page.take() {
            h.fetched -= 1;
            self.fetched -= 1;
            h.queue.push(page);
        }
        self.schedule(host);
    }

    // -------------------------------------------------------------------------

    pub fn complete_robots(
        &mut self,
        host: HostId,
        rules: RobotsRules,
        elapsed: Duration,
        now: Instant,
    ) {
        self.in_flight -= 1;
        let h = &mut self.hosts[host as usize];
        h.in_flight = false;
        if matches!(rules, RobotsRules::Unreachable) {
            // RFC 9309: fetch nothing while robots.txt is unreachable; retry with backoff, then give up.
            h.robots = None;
            h.robots_attempts += 1;
            if h.robots_attempts >= self.cfg.max_robots_attempts {
                self.stats.dropped_dead += h.kill(&mut self.urls);
                return;
            }
            h.next_allowed = now + self.cfg.robots_retry * 2u32.pow(h.robots_attempts - 1);
        } else {
            h.robots_attempts = 0;
            let crawl_delay = rules.crawl_delay().unwrap_or_default();
            h.robots = Some((rules, now));
            h.delay = base_delay(&self.cfg, crawl_delay, elapsed);
            h.next_allowed = now + h.delay;
        }
        self.schedule(host);
    }

    // -------------------------------------------------------------------------

    /// The wait between two fetches from `host` as it stands, `Retry-After` aside.
    pub fn delay(&self, host: HostId) -> Duration {
        self.hosts[host as usize].delay
    }

    // -------------------------------------------------------------------------

    pub fn host_name(&self, host: HostId) -> &str {
        &self.hosts[host as usize].name
    }

    // -------------------------------------------------------------------------

    /// O(hosts); called for progress lines every few seconds, not per URL.
    pub fn stats(&self) -> FrontierStats {
        FrontierStats {
            hosts: self.hosts.len(),
            dead_hosts: self.hosts.iter().filter(|h| h.dead).count(),
            queued: self.hosts.iter().map(|h| h.queue.len()).sum(),
            ..self.stats.clone()
        }
    }

    // -------------------------------------------------------------------------

    fn enqueue(&mut self, entry: UrlEntry, now: Instant) {
        let Some(id) = host_id(&mut self.hosts, &mut self.ids, &entry.url, now) else {
            return;
        };
        let h = &mut self.hosts[id as usize];
        let place = self.urls.queued(&entry);
        if h.dead {
            self.urls.done(place.at);
            self.stats.dropped_dead += 1;
            return;
        }
        h.queue.push(Queued::new(&entry, place));
        if h.ready.is_some_and(|best| best < entry.priority) {
            h.ready = Some(entry.priority);
            self.seq += 1;
            self.ready.push((entry.priority, Reverse(self.seq), id));
        }
        self.schedule(id);
    }

    // -------------------------------------------------------------------------

    /// The host's next job: robots.txt if its rules are missing or stale, else its best allowed URL.
    /// `None` (host stays unscheduled) if robots or the page cap dropped everything it had.
    fn dispatch(&mut self, id: HostId, now: Instant) -> Option<Job> {
        let h = &mut self.hosts[id as usize];
        h.scheduled = false;
        h.ready = None;
        if h.dead {
            return None;
        }
        let rules = match &h.robots {
            Some((rules, fetched_at)) if now.duration_since(*fetched_at) < ROBOTS_TTL => rules,
            _ => {
                h.in_flight = true;
                let url = h.robots_url.clone();
                return Some(Job::Robots { host: id, url });
            }
        };
        if h.fetched >= self.cfg.per_host_cap {
            self.stats.dropped_cap += h.drop_queue(&mut self.urls);
            return None;
        }
        while let Some(q) = h.queue.pop() {
            let entry = self.urls.read(q.place())?; // an error ends the crawl: see `check`
            if !rules.allowed(&entry.url) {
                self.urls.done(q.at.0);
                self.stats.dropped_disallowed += 1;
                continue;
            }
            h.in_flight = true;
            h.fetched += 1;
            h.page = Some(q);
            self.fetched += 1;
            // What the random picks are behind `explore`, caught up within a few percent more
            // links. It changes here only, so all links of a page have the same chance: one that
            // sank with each pick would favor the top of the page.
            let behind = self.cfg.explore * self.fetched as f64 - self.won as f64;
            self.chance = 30.0 * behind / self.seen.len() as f64;
            return Some(Job::Page { host: id, entry });
        }
        None
    }

    // -------------------------------------------------------------------------

    /// Put the host in the waiting heap, unless it's dead, busy, already scheduled or has nothing queued.
    fn schedule(&mut self, id: HostId) {
        let h = &mut self.hosts[id as usize];
        if !h.dead && !h.in_flight && !h.scheduled && !h.queue.is_empty() {
            h.scheduled = true;
            self.waiting.push(Reverse((h.next_allowed, id)));
        }
    }
}
