//! Crawl statistics. The scheduler is the only owner of a `Tally`, so the counters are plain
//! fields with no atomics; `progress` snapshots it for the live display, and `report` turns it
//! into the `report.json` summary at the end.

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{frontier::FrontierStats, store::StoreSummary};

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Tally {
    /// Page fetches that got a response, whatever the status.
    pub pages: u64,
    /// Body bytes read (decoded, capped).
    pub bytes: u64,
    pub status: BTreeMap<u16, u64>,
    /// Failed fetches by `FetchError::kind`.
    pub errors: BTreeMap<String, u64>,
    pub retries: u64,
    pub redirects: u64,
    pub non_html: u64,
    pub robots_fetches: u64,
    /// One entry per page response.
    // ponytail: 4 B per page; swap for a fixed-size histogram if crawls reach 100M+ pages.
    pub latencies_ms: Vec<u32>,
    /// Time with a free fetch slot but no host allowed yet: the cost of politeness.
    pub idle_slot: Duration,
    /// Network outages noticed (a run of fetches failing with no response at all).
    pub outages: u64,
    /// Time fetching was paused for them.
    pub outage: Duration,
    /// Fetches caught in an outage, given back to the frontier at no cost to budget or host.
    pub excused: u64,
    /// Pages read as the browser showed them (`PageRecord::rendered`).
    #[serde(default)]
    pub rendered: u64,
    /// Pages that were bot checks (`PageRecord::bot_check`).
    #[serde(default)]
    pub bot_checks: u64,
}

// -----------------------------------------------------------------------------

#[derive(Serialize, Debug)]
pub struct Report {
    pub wall_secs: f64,
    pub pages: u64,
    pub pages_per_sec: f64,
    pub bytes: u64,
    pub status: BTreeMap<u16, u64>,
    pub errors: BTreeMap<String, u64>,
    pub retries: u64,
    pub redirects: u64,
    pub non_html: u64,
    pub robots_fetches: u64,
    pub idle_slot_secs: f64,
    pub outages: u64,
    pub outage_secs: f64,
    pub excused: u64,
    pub rendered: u64,
    pub bot_checks: u64,
    pub latency_p50_ms: u32,
    pub latency_p99_ms: u32,
    /// User + system CPU of the whole process, or of all of them. `None` off Linux.
    pub cpu_secs: Option<f64>,
    /// Peak resident memory in MiB; with several processes, the sum of their peaks. `None` off
    /// Linux.
    pub peak_rss_mb: Option<f64>,
    pub frontier: FrontierStats,
    pub store: StoreSummary,
}

// -----------------------------------------------------------------------------

/// Everything a finished crawl counted, which `report` sums up. Workers send theirs to the
/// coordinator, which adds them up first: percentiles can't be added, but latencies can.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Totals {
    pub wall: Duration,
    pub tally: Tally,
    pub frontier: FrontierStats,
    pub store: StoreSummary,
    pub cpu_secs: Option<f64>,
    pub peak_rss_mb: Option<f64>,
}

// -----------------------------------------------------------------------------

impl Totals {
    /// Adds another worker's counts. The wall time is the longest: they ran side by side.
    pub fn add(&mut self, other: Totals) {
        self.wall = self.wall.max(other.wall);
        let (t, o) = (&mut self.tally, other.tally);
        t.pages += o.pages;
        t.bytes += o.bytes;
        add_counts(&mut t.status, o.status);
        add_counts(&mut t.errors, o.errors);
        t.retries += o.retries;
        t.redirects += o.redirects;
        t.non_html += o.non_html;
        t.robots_fetches += o.robots_fetches;
        t.latencies_ms.extend(o.latencies_ms);
        t.idle_slot += o.idle_slot;
        t.outages += o.outages;
        t.outage += o.outage;
        t.excused += o.excused;
        t.rendered += o.rendered;
        t.bot_checks += o.bot_checks;
        add_frontier(&mut self.frontier, &other.frontier);
        let (s, o) = (&mut self.store, other.store);
        s.records += o.records;
        s.warc_records += o.warc_records;
        s.warc_files += o.warc_files;
        s.exact_dups += o.exact_dups;
        s.near_dups += o.near_dups;
        self.cpu_secs = add_usage(self.cpu_secs, other.cpu_secs);
        self.peak_rss_mb = add_usage(self.peak_rss_mb, other.peak_rss_mb);
    }

    // -------------------------------------------------------------------------

    pub fn report(self) -> Report {
        let mut tally = self.tally;
        tally.latencies_ms.sort_unstable();
        Report {
            wall_secs: self.wall.as_secs_f64(),
            pages: tally.pages,
            pages_per_sec: per_sec(tally.pages, self.wall),
            bytes: tally.bytes,
            status: tally.status,
            errors: tally.errors,
            retries: tally.retries,
            redirects: tally.redirects,
            non_html: tally.non_html,
            robots_fetches: tally.robots_fetches,
            idle_slot_secs: tally.idle_slot.as_secs_f64(),
            outages: tally.outages,
            outage_secs: tally.outage.as_secs_f64(),
            excused: tally.excused,
            rendered: tally.rendered,
            bot_checks: tally.bot_checks,
            latency_p50_ms: percentile(&tally.latencies_ms, 0.5),
            latency_p99_ms: percentile(&tally.latencies_ms, 0.99),
            cpu_secs: self.cpu_secs,
            peak_rss_mb: self.peak_rss_mb,
            frontier: self.frontier,
            store: self.store,
        }
    }
}

// -----------------------------------------------------------------------------

fn add_counts<K: Ord>(to: &mut BTreeMap<K, u64>, from: BTreeMap<K, u64>) {
    for (k, n) in from {
        *to.entry(k).or_default() += n;
    }
}

// -----------------------------------------------------------------------------

fn add_frontier(to: &mut FrontierStats, from: &FrontierStats) {
    to.hosts += from.hosts;
    to.dead_hosts += from.dead_hosts;
    to.queued += from.queued;
    to.dropped_disallowed += from.dropped_disallowed;
    to.dropped_cap += from.dropped_cap;
    to.dropped_dead += from.dropped_dead;
}

// -----------------------------------------------------------------------------

fn add_usage(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    a.zip(b).map(|(a, b)| a + b).or(a).or(b)
}

// -----------------------------------------------------------------------------

impl Tally {
    /// Counts one page response.
    pub fn page(&mut self, status: u16, bytes: u64, elapsed: Duration) {
        self.pages += 1;
        self.bytes += bytes;
        *self.status.entry(status).or_default() += 1;
        self.latencies_ms
            .push(u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX));
    }

    // -------------------------------------------------------------------------

    /// Closes the books at the end of a crawl, with this process's CPU and peak memory.
    pub fn totals(self, wall: Duration, frontier: FrontierStats, store: StoreSummary) -> Totals {
        Totals {
            wall,
            tally: self,
            frontier,
            store,
            cpu_secs: cpu_secs(),
            peak_rss_mb: peak_rss_mb(),
        }
    }

    // -------------------------------------------------------------------------

    /// A snapshot for the live display. Latency percentiles are over the last `RECENT`
    /// responses, so they follow what the crawl is doing now and cost little to compute.
    pub fn progress(
        &self,
        elapsed: Duration,
        in_flight: usize,
        frontier: FrontierStats,
        stopping: bool,
        paused: bool,
    ) -> Progress {
        let from = self.latencies_ms.len().saturating_sub(RECENT);
        let mut recent = self.latencies_ms[from..].to_vec();
        recent.sort_unstable();
        Progress {
            elapsed,
            pages: self.pages,
            errors: self.errors.values().sum(),
            bytes: self.bytes,
            status: self.status.clone(),
            retries: self.retries,
            in_flight,
            recent_p50_ms: percentile(&recent, 0.5),
            recent_p99_ms: percentile(&recent, 0.99),
            frontier,
            stopping,
            paused,
            saving: false,
            cpu_secs: cpu_secs(),
            peak_rss_mb: peak_rss_mb(),
            links: Links::default(),
        }
    }
}

/// Responses the live latency percentiles are taken over.
pub const RECENT: usize = 1024;

/// A running crawl as the live display sees it, sent a few times a second.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Progress {
    pub elapsed: Duration,
    /// Page fetches that got a response, whatever the status.
    pub pages: u64,
    /// Page fetches that failed without a response.
    pub errors: u64,
    pub bytes: u64,
    pub status: BTreeMap<u16, u64>,
    pub retries: u64,
    /// Fetches in flight, robots.txt included.
    pub in_flight: usize,
    pub recent_p50_ms: u32,
    pub recent_p99_ms: u32,
    pub frontier: FrontierStats,
    /// The shutdown signal fired: nothing new starts, and the fetches in flight are finishing.
    pub stopping: bool,
    /// The network is down: fetching is paused until a probe gets through.
    pub paused: bool,
    /// The last snapshot: fetching is over, and the parse pool and the store are writing what
    /// is left, which can take seconds.
    pub saving: bool,
    /// CPU and peak memory so far, as in `Report`.
    pub cpu_secs: Option<f64>,
    pub peak_rss_mb: Option<f64>,
    /// Only in a crawl split between workers.
    pub links: Links,
}

// -----------------------------------------------------------------------------

/// What the coordinator needs from each worker to tell when the whole crawl is over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Links {
    /// Nothing left to do here, unless another worker sends URLs.
    pub idle: bool,
    /// URLs sent to and received from the other workers so far.
    pub sent: u64,
    pub received: u64,
    /// The last poll this answers.
    pub poll: u64,
}

// -----------------------------------------------------------------------------

impl Progress {
    /// The whole crawl, from every worker's latest snapshot. The percentiles are stand-ins (the
    /// mean p50 and the worst p99); the report's are exact.
    pub fn sum(parts: &[Progress], elapsed: Duration) -> Progress {
        let mut all = Progress {
            // The workers' own goes on from before the crawl was resumed.
            elapsed: parts.iter().map(|p| p.elapsed).fold(elapsed, Ord::max),
            stopping: parts.iter().any(|p| p.stopping),
            // Down for everyone who still has something to fetch.
            paused: parts.iter().any(|p| p.paused)
                && parts.iter().all(|p| p.paused || p.links.idle),
            saving: !parts.is_empty() && parts.iter().all(|p| p.saving),
            ..Default::default()
        };
        let (mut p50s, mut answering) = (0u64, 0u64);
        for p in parts {
            all.pages += p.pages;
            all.errors += p.errors;
            all.bytes += p.bytes;
            add_counts(&mut all.status, p.status.clone());
            all.retries += p.retries;
            all.in_flight += p.in_flight;
            if p.pages > 0 {
                p50s += u64::from(p.recent_p50_ms);
                answering += 1;
            }
            all.recent_p99_ms = all.recent_p99_ms.max(p.recent_p99_ms);
            add_frontier(&mut all.frontier, &p.frontier);
            all.cpu_secs = add_usage(all.cpu_secs, p.cpu_secs);
            all.peak_rss_mb = add_usage(all.peak_rss_mb, p.peak_rss_mb);
        }
        all.recent_p50_ms = (p50s / answering.max(1)) as u32;
        all
    }
}

// -----------------------------------------------------------------------------

/// 0 for a zero duration rather than infinity, which JSON can't hold (serde_json writes null).
fn per_sec(n: u64, wall: Duration) -> f64 {
    let secs = wall.as_secs_f64();
    if secs > 0.0 { n as f64 / secs } else { 0.0 }
}

// -----------------------------------------------------------------------------

/// Nearest-rank percentile of ascending `sorted`: the smallest value with at least a fraction
/// `p` of the data at or below it. `p` outside 0..=1 acts as the nearest end (NaN as 0); empty
/// gives 0.
pub fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    // Shaved by one part in 10^12, so float error (0.07 × 100 = 7.000000000000001) can't push
    // the rank up by one. The cast saturates (negative and NaN give 0), and the clamp does the rest.
    let rank = (p * sorted.len() as f64 * (1.0 - 1e-12)).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

// -----------------------------------------------------------------------------

/// The `VmHWM` (peak resident set) line of `/proc/<pid>/status`, in kB.
pub fn parse_vmhwm_kb(status: &str) -> Option<u64> {
    let value = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    value.trim().strip_suffix("kB")?.trim_end().parse().ok()
}

// -----------------------------------------------------------------------------

/// User + system CPU seconds from `/proc/<pid>/stat`: fields 14 and 15, in ticks of 1/100 s
/// (USER_HZ, 100 on every mainstream Linux). Fields are counted after the last `)`, since the
/// command name in parentheses may itself hold spaces and `)`.
pub fn parse_cpu_secs(stat: &str) -> Option<f64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some((utime as f64 + stime as f64) / 100.0)
}

// -----------------------------------------------------------------------------

pub fn peak_rss_mb() -> Option<f64> {
    let kb = parse_vmhwm_kb(&std::fs::read_to_string("/proc/self/status").ok()?)?;
    Some(kb as f64 / 1024.0)
}

// -----------------------------------------------------------------------------

pub fn cpu_secs() -> Option<f64> {
    parse_cpu_secs(&std::fs::read_to_string("/proc/self/stat").ok()?)
}
