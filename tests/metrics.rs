use std::{
    collections::{BTreeMap, BTreeSet},
    hint::black_box,
    time::Duration,
};

use mccrawl::{
    frontier::FrontierStats,
    metrics::{
        Links, Progress, Tally, Totals, cpu_secs, parse_cpu_secs, parse_vmhwm_kb, peak_rss_mb,
        percentile,
    },
    store::StoreSummary,
};
use serde_json::Value;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn keys(v: &Value) -> BTreeSet<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}

// ---- percentile ----

#[test]
fn percentile_nearest_rank() {
    let v: Vec<u32> = (1..=100).collect();
    assert_eq!(percentile(&v, 0.5), 50);
    assert_eq!(percentile(&v, 0.99), 99);
    assert_eq!(percentile(&[], 0.5), 0);
    // The ends, and p outside 0..=1.
    assert_eq!(percentile(&v, 0.0), 1);
    assert_eq!(percentile(&v, 1.0), 100);
    assert_eq!(percentile(&v, 1.5), 100);
    assert_eq!(percentile(&v, f64::INFINITY), 100);
    assert_eq!(percentile(&v, -0.5), 1);
    assert_eq!(percentile(&v, f64::NAN), 1);
    assert_eq!((percentile(&[7], 0.0), percentile(&[7], 0.99)), (7, 7));
    // Just past a rank boundary moves up one.
    assert_eq!(percentile(&v, 0.501), 51);
    assert_eq!(
        (percentile(&[10, 20], 0.5), percentile(&[10, 20], 0.51)),
        (10, 20)
    );
    assert_eq!(
        (
            percentile(&[5, 5, 5, 9], 0.75),
            percentile(&[5, 5, 5, 9], 0.76)
        ),
        (5, 9)
    );
}

#[test]
fn percentile_matches_exact_integer_ranks() {
    // Nearest rank is ceil(p·n), at least 1. With p = k/100 or k/1000 that is exact integer math,
    // so float error (0.07 × 100 = 7.000000000000001) must never shift the answer.
    for n in [1usize, 2, 3, 7, 10, 99, 100, 101, 1000, 12_345] {
        let v: Vec<u32> = (0..n as u32).map(|i| i * 3).collect(); // distinct, so an off-by-one shows
        for (k, scale) in (0..=100)
            .map(|k| (k, 100))
            .chain((0..=1000).map(|k| (k, 1000)))
        {
            let rank = (k * n).div_ceil(scale).max(1);
            let p = k as f64 / scale as f64;
            assert_eq!(percentile(&v, p), v[rank - 1], "n={n} p={k}/{scale}");
        }
    }
}

// ---- /proc parsing ----

#[test]
fn vmhwm_parsing() {
    assert_eq!(
        parse_vmhwm_kb("Name:\tx\nVmHWM:\t  12345 kB\n"),
        Some(12345)
    );
    let real = "Name:\tmccrawl\nVmPeak:\t  900000 kB\nVmSize:\t  800000 kB\n\
                VmHWM:\t   54321 kB\nVmRSS:\t   40000 kB\n";
    assert_eq!(
        parse_vmhwm_kb(real),
        Some(54321),
        "the peak, not VmPeak or VmRSS"
    );
    assert_eq!(parse_vmhwm_kb("VmHWM:\t0 kB"), Some(0));
    assert_eq!(
        parse_vmhwm_kb("VmHWM:\t18446744073709551615 kB"),
        Some(u64::MAX)
    );
    for bad in [
        "",
        "Name:\tx\n",
        "VmRSS:\t5 kB\n",
        "VmHWM:\t12345\n",
        "VmHWM:\t12345 MB\n",
        "VmHWM:\tlots kB\n",
        "VmHWM:\t-5 kB\n",
        "VmHWM:\t18446744073709551616 kB\n",
        " VmHWM:\t5 kB\n",
    ] {
        assert_eq!(parse_vmhwm_kb(bad), None, "{bad:?}");
    }
}

#[test]
fn cpu_time_parsing() {
    assert_eq!(
        parse_cpu_secs("1 (my (weird) comm) S 0 0 0 0 0 0 0 0 0 0 250 150 0 0"),
        Some(4.0)
    );
    // A full line as Linux writes it: utime 1234, stime 56 ticks.
    let real = "4242 (mccrawl) R 1 4242 4242 34816 4242 4194304 1520 0 0 0 1234 56 0 0 20 0 9 0 \
                123456 1234567 890 18446744073709551615 1 1 0 0 0 0 0 4096 17920 0 0 0 17 3 0 0 0 0 0";
    assert_eq!(parse_cpu_secs(real), Some(12.9));
    // A command name holding ") " and numbers, which splitting at the first ')' would miscount.
    assert_eq!(
        parse_cpu_secs("7 (a) 1 2 3 4 5 6 7 8 9 10 11) R 0 0 0 0 0 0 0 0 0 0 100 0"),
        Some(1.0)
    );
    // Huge tick counts don't overflow.
    let huge = format!("1 (x) S{} {} {}", " 0".repeat(10), u64::MAX, u64::MAX);
    assert!(parse_cpu_secs(&huge).unwrap() > 3e17);
    for bad in [
        "",
        "1 (x) S 0 0 0",
        "1 x S 0 0 0 0 0 0 0 0 0 0 1 2",
        "1 (x) S 0 0 0 0 0 0 0 0 0 0 1",
        "1 (x) S 0 0 0 0 0 0 0 0 0 0 1 two",
        "1 (x) S 0 0 0 0 0 0 0 0 0 0 -1 2",
    ] {
        assert_eq!(parse_cpu_secs(bad), None, "{bad:?}");
    }
}

#[test]
fn live_readers_track_this_process() {
    // Newer kernels (seen on 7.3) count RSS per CPU, in batches of up to 64 pages on 32 CPUs, so
    // a reading can be off by 8 MiB. Twice that is still far from the 64 MiB measured here.
    let slack = 16.0;
    let rss0 = peak_rss_mb().expect("VmHWM on Linux");
    // 64 MiB actually written to (vec! of a nonzero byte fills every page)...
    let big = black_box(vec![1u8; 64 << 20]);
    let rss1 = peak_rss_mb().unwrap();
    assert!(rss1 >= rss0 + 64.0 - slack, "{rss0} -> {rss1}");
    let kb = parse_vmhwm_kb(&std::fs::read_to_string("/proc/self/status").unwrap()).unwrap();
    assert!(
        (rss1 - kb as f64 / 1024.0).abs() < slack,
        "{rss1} MiB, but VmHWM is {kb} kB"
    );
    drop(big);
    // A high-water mark stays up after the memory is freed (VmRSS would fall by 64 MiB).
    let rss2 = peak_rss_mb().unwrap();
    assert!(
        rss2 >= rss1 - slack,
        "the high-water mark fell: {rss1} -> {rss2}"
    );

    // ...and 300 ms of CPU work, as the kernel counts it for this thread: on a busy machine it
    // takes longer than 300 ms.
    let worked = || {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime only fills in the timespec it is given.
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) },
            0
        );
        Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    };
    let cpu0 = cpu_secs().expect("/proc/self/stat on Linux");
    let start = worked();
    let mut x = 0u64;
    while worked() < start + ms(300) {
        x = black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
    }
    let cpu1 = cpu_secs().unwrap();
    assert!(cpu1 - cpu0 >= 0.2, "{cpu0} -> {cpu1}");
}

// ---- Tally ----

#[test]
fn page_counts_and_saturates_latency() {
    let mut t = Tally::default();
    t.page(200, 1000, Duration::from_micros(1500)); // whole milliseconds, rounded down
    t.page(200, 0, Duration::from_micros(999));
    t.page(404, 10, Duration::MAX);
    t.page(200, 5, ms(u32::MAX as u64)); // exactly fits
    t.page(200, 5, ms(u32::MAX as u64 + 1));
    assert_eq!((t.pages, t.bytes), (5, 1020));
    assert_eq!(t.status, BTreeMap::from([(200, 4), (404, 1)]));
    assert_eq!(t.latencies_ms, [1, 0, u32::MAX, u32::MAX, u32::MAX]);
}

#[test]
fn report_carries_every_count() {
    let mut t = Tally::default();
    for l in [30, 10, 20, 40, 1000, 50, 60, 70, 80, 90] {
        t.page(200, 100, ms(l)); // out of order on purpose
    }
    t.page(503, 0, ms(5));
    t.errors.insert("timeout".into(), 2);
    t.errors.insert("connect".into(), 1);
    (t.retries, t.redirects, t.non_html, t.robots_fetches) = (3, 4, 5, 6);
    t.idle_slot = ms(1500);
    (t.outages, t.outage, t.excused) = (2, ms(2500), 14);
    (t.rendered, t.bot_checks) = (15, 16);
    let f = FrontierStats {
        hosts: 7,
        dead_hosts: 1,
        queued: 8,
        dropped_disallowed: 9,
        dropped_cap: 10,
        dropped_dead: 11,
    };
    let s = StoreSummary {
        records: 12,
        warc_records: 13,
        warc_files: 1,
        exact_dups: 2,
        near_dups: 3,
    };
    let r = t.totals(Duration::from_secs(2), f, s).report();

    assert_eq!(
        (r.wall_secs, r.pages, r.pages_per_sec, r.bytes),
        (2.0, 11, 5.5, 1000)
    );
    // Sorted: 5 10 20 30 40 50 60 70 80 90 1000. Ranks ceil(5.5) = 6 and ceil(10.89) = 11.
    assert_eq!((r.latency_p50_ms, r.latency_p99_ms), (50, 1000));
    assert_eq!(r.status, BTreeMap::from([(200, 10), (503, 1)]));
    assert_eq!(
        r.errors,
        BTreeMap::from([("connect".into(), 1), ("timeout".into(), 2)])
    );
    assert_eq!(
        (r.retries, r.redirects, r.non_html, r.robots_fetches),
        (3, 4, 5, 6)
    );
    assert_eq!(r.idle_slot_secs, 1.5);
    assert_eq!((r.outages, r.outage_secs, r.excused), (2, 2.5, 14));
    assert_eq!((r.rendered, r.bot_checks), (15, 16));
    assert!(r.cpu_secs.is_some() && r.peak_rss_mb.is_some());

    let j = serde_json::to_value(&r).unwrap();
    let want = [
        "bot_checks",
        "bytes",
        "cpu_secs",
        "errors",
        "frontier",
        "idle_slot_secs",
        "latency_p50_ms",
        "latency_p99_ms",
        "non_html",
        "outage_secs",
        "outages",
        "excused",
        "pages",
        "pages_per_sec",
        "peak_rss_mb",
        "redirects",
        "rendered",
        "retries",
        "robots_fetches",
        "status",
        "store",
        "wall_secs",
    ];
    assert_eq!(keys(&j), BTreeSet::from(want));
    let frontier = [
        "dead_hosts",
        "dropped_cap",
        "dropped_dead",
        "dropped_disallowed",
        "hosts",
        "queued",
    ];
    assert_eq!(keys(&j["frontier"]), BTreeSet::from(frontier));
    let store = [
        "exact_dups",
        "near_dups",
        "records",
        "warc_files",
        "warc_records",
    ];
    assert_eq!(keys(&j["store"]), BTreeSet::from(store));
    assert_eq!(
        (&j["status"]["200"], &j["status"]["503"]),
        (&Value::from(10), &Value::from(1))
    );
    assert_eq!(j["errors"]["timeout"], 2);
    assert_eq!(
        (&j["frontier"]["hosts"], &j["frontier"]["dropped_dead"]),
        (&Value::from(7), &Value::from(11))
    );
    assert_eq!(
        (&j["store"]["records"], &j["store"]["near_dups"]),
        (&Value::from(12), &Value::from(3))
    );
}

#[test]
fn an_empty_or_instant_crawl_reports_zeros_not_nulls() {
    let r = Tally::default()
        .totals(
            Duration::ZERO,
            FrontierStats::default(),
            StoreSummary::default(),
        )
        .report();
    assert_eq!(
        (r.pages, r.pages_per_sec, r.latency_p50_ms, r.latency_p99_ms),
        (0, 0.0, 0, 0)
    );
    let mut t = Tally::default();
    t.page(200, 1, ms(1));
    let r = t
        .totals(
            Duration::ZERO,
            FrontierStats::default(),
            StoreSummary::default(),
        )
        .report();
    assert_eq!(r.pages_per_sec, 0.0, "not infinity");
    let j = serde_json::to_value(&r).unwrap();
    assert_eq!(
        j["pages_per_sec"], 0.0,
        "JSON has no infinity; serde_json would write null"
    );
}

#[test]
fn progress_snapshot_has_every_count_and_only_recent_latencies() {
    let mut t = Tally::default();
    // Old, slow responses, then the last 1,024: 1..=1024 ms, newest first (so unsorted).
    for _ in 0..976 {
        t.page(200, 1, ms(60_000));
    }
    for v in (1..=1024).rev() {
        t.page(if v % 2 == 0 { 200 } else { 404 }, 2, ms(v));
    }
    t.errors.insert("timeout".into(), 2);
    t.errors.insert("connect".into(), 3);
    t.retries = 4;
    let f = FrontierStats {
        hosts: 12,
        dead_hosts: 3,
        queued: 456,
        ..Default::default()
    };
    let p = t.progress(ms(1500), 7, f, true, true);
    assert_eq!(
        (
            p.elapsed,
            p.pages,
            p.errors,
            p.bytes,
            p.retries,
            p.in_flight,
            p.stopping,
            p.paused
        ),
        (ms(1500), 2000, 5, 976 + 2048, 4, 7, true, true)
    );
    assert_eq!(p.status, BTreeMap::from([(200, 976 + 512), (404, 512)]));
    // Only the crawler's last snapshot is marked saving.
    assert!(!p.saving);
    assert_eq!(
        (p.frontier.hosts, p.frontier.dead_hosts, p.frontier.queued),
        (12, 3, 456)
    );
    // Over the last 1,024 responses: not one of the 60 s ones (1,025 would take one in, and
    // 1,023 would give p99 = 1013).
    assert_eq!((p.recent_p50_ms, p.recent_p99_ms), (512, 1014));
    // The snapshot leaves the tally as it was.
    assert_eq!(
        (
            t.latencies_ms.len(),
            t.latencies_ms[976],
            t.latencies_ms[1999]
        ),
        (2000, 1024, 1)
    );
    // Fewer responses than the window: all of them. None: zeros.
    let mut few = Tally::default();
    few.page(200, 0, ms(9));
    few.page(200, 0, ms(5));
    let p = few.progress(ms(1), 0, FrontierStats::default(), false, false);
    assert_eq!(
        (p.recent_p50_ms, p.recent_p99_ms, p.stopping, p.paused),
        (5, 9, false, false)
    );
    let p = Tally::default().progress(Duration::ZERO, 0, FrontierStats::default(), false, false);
    assert_eq!(
        (p.pages, p.errors, p.recent_p50_ms, p.recent_p99_ms),
        (0, 0, 0, 0)
    );
}

#[test]
fn totals_of_several_workers_add_up_to_one_report() {
    let part = |pages: &[u64], errors: &[(&str, u64)], n: u64| {
        let mut t = Tally::default();
        for &v in pages {
            t.page(if v % 2 == 0 { 200 } else { 404 }, 10, ms(v));
        }
        for (kind, n) in errors {
            t.errors.insert((*kind).into(), *n);
        }
        (t.retries, t.redirects, t.non_html) = (n, 2 * n, 3 * n);
        (t.robots_fetches, t.outages, t.excused) = (4 * n, 5 * n, 6 * n);
        (t.rendered, t.bot_checks) = (14 * n, 15 * n);
        (t.idle_slot, t.outage) = (ms(100 * n), ms(200 * n));
        let k = n as usize;
        let frontier = FrontierStats {
            hosts: 10 * k,
            dead_hosts: k,
            queued: 100 * k,
            dropped_disallowed: 7 * n,
            dropped_cap: 8 * n,
            dropped_dead: 9 * n,
        };
        let store = StoreSummary {
            records: 10 * n,
            warc_records: 11 * n,
            warc_files: n as u32,
            exact_dups: 12 * n,
            near_dups: 13 * n,
        };
        let totals = t.totals(ms(1000 * n), frontier, store);
        Totals {
            cpu_secs: (n == 1).then_some(1.5),
            peak_rss_mb: Some(50.0 * n as f64),
            ..totals
        }
    };
    let mut all = part(&[2, 4], &[("timeout", 1)], 1);
    // Through JSON, as they travel from a worker to the coordinator.
    let sent = serde_json::to_string(&part(&[1, 3, 100], &[("timeout", 2), ("connect", 5)], 2));
    all.add(serde_json::from_str(&sent.unwrap()).unwrap());
    let r = all.report();
    assert_eq!((r.pages, r.bytes), (5, 50));
    assert_eq!(r.status, BTreeMap::from([(200, 3), (404, 2)]));
    assert_eq!(
        r.errors,
        BTreeMap::from([("connect".into(), 5), ("timeout".into(), 3)])
    );
    assert_eq!((r.retries, r.redirects, r.non_html), (3, 6, 9));
    assert_eq!((r.robots_fetches, r.outages, r.excused), (12, 15, 18));
    assert_eq!((r.rendered, r.bot_checks), (42, 45));
    assert!((r.idle_slot_secs - 0.3).abs() < 1e-9 && (r.outage_secs - 0.6).abs() < 1e-9);
    // Exact percentiles over everyone's pages; the two ran side by side, so the longest time.
    assert_eq!((r.latency_p50_ms, r.latency_p99_ms), (3, 100));
    assert_eq!((r.wall_secs, r.pages_per_sec), (2.0, 2.5));
    let f = &r.frontier;
    assert_eq!((f.hosts, f.dead_hosts, f.queued), (30, 3, 300));
    assert_eq!(
        (f.dropped_disallowed, f.dropped_cap, f.dropped_dead),
        (21, 24, 27)
    );
    let s = &r.store;
    assert_eq!((s.records, s.warc_records, s.warc_files), (30, 33, 3));
    assert_eq!((s.exact_dups, s.near_dups), (36, 39));
    // A worker that can't tell its CPU time doesn't hide the others'.
    assert_eq!((r.cpu_secs, r.peak_rss_mb), (Some(1.5), Some(150.0)));
}

#[test]
fn progress_of_several_workers_adds_up() {
    let part = |n: u64| Progress {
        elapsed: ms(77),
        pages: n,
        errors: 2 * n,
        bytes: 3 * n,
        status: BTreeMap::from([(200, n), (200 + n as u16, 1)]),
        retries: 4 * n,
        in_flight: 5 * n as usize,
        recent_p50_ms: 100 * n as u32,
        recent_p99_ms: 1000 * n as u32,
        frontier: FrontierStats {
            hosts: n as usize,
            queued: 2 * n as usize,
            ..Default::default()
        },
        cpu_secs: Some(n as f64),
        peak_rss_mb: Some(10.0 * n as f64),
        ..Default::default()
    };
    let all = Progress::sum(&[part(1), part(3), part(0)], ms(5000));
    assert_eq!((all.elapsed, all.pages, all.errors), (ms(5000), 4, 8));
    assert_eq!((all.bytes, all.retries, all.in_flight), (12, 16, 20));
    assert_eq!(all.status, BTreeMap::from([(200, 5), (201, 1), (203, 1)]));
    // The mean p50 of the workers with pages, and the worst p99.
    assert_eq!((all.recent_p50_ms, all.recent_p99_ms), (200, 3000));
    assert_eq!((all.frontier.hosts, all.frontier.queued), (4, 8));
    assert_eq!((all.cpu_secs, all.peak_rss_mb), (Some(4.0), Some(40.0)));
    assert!(!all.stopping && !all.paused && !all.saving);

    let state = |stopping, paused, saving, idle| Progress {
        stopping,
        paused,
        saving,
        links: Links {
            idle,
            ..Default::default()
        },
        ..Default::default()
    };
    let sum = |parts: &[Progress]| {
        let p = Progress::sum(parts, ms(1));
        (p.stopping, p.paused, p.saving)
    };
    let (busy, idle) = (
        state(false, false, false, false),
        state(false, false, false, true),
    );
    let (stopping, paused) = (
        state(true, false, false, false),
        state(false, true, false, false),
    );
    let saving = state(false, false, true, false);
    // Stopping as soon as one is; paused only if nobody can fetch; saving once all are.
    assert_eq!(sum(&[busy.clone(), stopping]), (true, false, false));
    assert_eq!(sum(&[busy.clone(), paused.clone()]), (false, false, false));
    assert_eq!(sum(&[idle.clone(), paused]), (false, true, false));
    assert_eq!(sum(&[idle.clone(), idle]), (false, false, false));
    assert_eq!(sum(&[busy, saving.clone()]), (false, false, false));
    assert_eq!(sum(&[saving.clone(), saving]), (false, false, true));
    assert_eq!(sum(&[]), (false, false, false));
}
