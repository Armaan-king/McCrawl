use mccrawl::frontier::{
    Frontier, FrontierConfig, FrontierStats, HostId, Job, LOTTERY, Next, Outcome, UrlEntry,
};
use mccrawl::journal::Journal;
use mccrawl::robots::RobotsRules;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use url::Url;

const DAY: u64 = 24 * 60 * 60;

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn cfg() -> FrontierConfig {
    FrontierConfig {
        min_delay: s(1),
        delay_factor: 0.0,
        per_host_cap: 100,
        max_backoff: s(600),
        max_host_failures: 5,
        robots_retry: s(60),
        max_robots_attempts: 3,
        explore: 0.0,
    }
}

/// The path of a new URL file.
fn url_file() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, SeqCst);
    let path = std::env::temp_dir().join(format!("mccrawl-frontier-{}-{n}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// A frontier on a URL file of its own, which is gone once the frontier is.
fn frontier(cfg: FrontierConfig) -> Frontier {
    let path = url_file();
    let urls = Journal::create(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    Frontier::new(cfg, urls)
}

/// The frontier's state as a save holds it.
fn save(f: &mut Frontier, now: Instant) -> String {
    serde_json::to_string(&f.save(now).unwrap().0).unwrap()
}

fn restore(
    cfg: FrontierConfig,
    urls: &Path,
    saved: &str,
    away: Duration,
    now: Instant,
) -> Frontier {
    Frontier::restore(cfg, urls, &serde_json::from_str(saved).unwrap(), away, now).unwrap()
}

fn e(u: &str, depth: u16) -> UrlEntry {
    UrlEntry {
        depth,
        priority: -(depth as i32),
        ..UrlEntry::seed(Url::parse(u).unwrap())
    }
}

fn job(f: &mut Frontier, now: Instant) -> Job {
    match f.next(now) {
        Next::Job(j) => j,
        other => panic!("expected job, got {other:?}"),
    }
}

fn page_url(j: Job) -> String {
    match j {
        Job::Page { entry, .. } => entry.url.to_string(),
        j => panic!("{j:?}"),
    }
}

/// Take the next robots job, complete it with AllowAll at time `t`, return its host id.
fn allow(f: &mut Frontier, t: Instant) -> HostId {
    let Job::Robots { host, .. } = job(f, t) else {
        panic!("expected robots job")
    };
    f.complete_robots(host, RobotsRules::AllowAll, ms(0), t);
    host
}

/// Advance `t` by 1 s, take the host's next page job and complete it with `outcome`.
fn fetch_once(f: &mut Frontier, h: HostId, t: &mut Instant, outcome: Outcome) {
    *t += s(1);
    job(f, *t);
    f.complete_page(h, outcome, *t);
}

#[test]
fn robots_first_then_page_after_delay() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    assert!(f.push(e("https://a.com/1", 0), t0));
    let Job::Robots { host, url } = job(&mut f, t0) else {
        panic!()
    };
    assert_eq!(url.as_str(), "https://a.com/robots.txt");
    assert!(matches!(f.next(t0), Next::Idle));
    f.complete_robots(host, RobotsRules::AllowAll, ms(10), t0);
    assert!(matches!(f.next(t0), Next::WaitUntil(t) if t == t0 + s(1)));
    assert_eq!(page_url(job(&mut f, t0 + s(1))), "https://a.com/1");
}

#[test]
fn one_in_flight_per_host_and_delay_between_requests() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let h = allow(&mut f, t0);
    let t1 = t0 + s(1);
    job(&mut f, t1);
    assert!(matches!(f.next(t1), Next::Idle));
    f.complete_page(h, Outcome::Ok { elapsed: ms(10) }, t1);
    assert!(matches!(f.next(t1 + ms(999)), Next::WaitUntil(t) if t == t1 + s(1)));
    assert_eq!(page_url(job(&mut f, t1 + s(1))), "https://a.com/2");
}

#[test]
fn ready_hosts_are_served_best_priority_first() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/deep", 3), t0);
    f.push(e("https://b.com/root", 0), t0);
    allow(&mut f, t0); // b.com (better priority) gets its robots fetched first
    allow(&mut f, t0);
    assert_eq!(page_url(job(&mut f, t0 + s(1))), "https://b.com/root");
    assert_eq!(page_url(job(&mut f, t0 + s(1))), "https://a.com/deep");
}

#[test]
fn a_better_url_moves_a_host_up_while_it_waits_for_a_slot() {
    let mut t = Instant::now();
    let mut f = frontier(cfg());
    for (host, depth) in [("x", 0), ("low", 9), ("mid", 5), ("last", 7)] {
        f.push(e(&format!("https://{host}.com/"), depth), t);
    }
    (0..4).for_each(|_| _ = allow(&mut f, t));
    t += s(1);
    // All four are allowed now; one slot was free, so three wait.
    assert_eq!(page_url(job(&mut f, t)), "https://x.com/");
    f.push(e("https://low.com/worse", 12), t);
    f.push(e("https://low.com/good", 4), t);
    f.push(e("https://low.com/better", 3), t);
    f.push(e("https://mid.com/worse", 12), t); // doesn't move it down
    let Job::Page { host: low, entry } = job(&mut f, t) else {
        panic!()
    };
    assert_eq!(entry.url.as_str(), "https://low.com/better");
    // It is busy, wherever else it stood in line.
    assert_eq!(page_url(job(&mut f, t)), "https://mid.com/");
    assert_eq!(page_url(job(&mut f, t)), "https://last.com/");
    assert!(matches!(f.next(t), Next::Idle));
    for want in ["good", "", "worse"] {
        f.complete_page(low, Outcome::Ok { elapsed: ms(0) }, t);
        assert!(matches!(f.next(t), Next::WaitUntil(u) if u == t + s(1)));
        t += s(1);
        assert_eq!(page_url(job(&mut f, t)), format!("https://low.com/{want}"));
    }
}

#[test]
fn dedups_but_requeue_bypasses() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    assert!(f.push(e("https://a.com/1", 0), t0));
    assert!(!f.push(e("https://a.com/1", 0), t0));
    f.requeue(e("https://a.com/1", 0), t0);
    assert_eq!(f.stats().queued, 2);
}

#[test]
fn adaptive_delay_follows_response_time() {
    let t0 = Instant::now();
    let mut f = frontier(FrontierConfig {
        delay_factor: 5.0,
        ..cfg()
    });
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let h = allow(&mut f, t0);
    job(&mut f, t0 + s(1));
    f.complete_page(h, Outcome::Ok { elapsed: ms(400) }, t0 + s(2));
    // 5 × 400 ms = 2 s, which beats the 1 s minimum
    assert!(matches!(f.next(t0 + s(2)), Next::WaitUntil(t) if t == t0 + s(4)));
    assert_eq!(f.delay(h), s(2));
}

#[test]
fn rate_limit_backoff_doubles_halves_and_honors_retry_after() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for i in 0..5 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0 + s(1);
    job(&mut f, t);
    let limited = |retry_after| Outcome::RateLimited {
        elapsed: ms(0),
        retry_after,
    };
    f.complete_page(h, limited(Some(s(30))), t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(30))); // backoff 2 → 2 s; Retry-After wins
    assert_eq!(f.delay(h), s(2)); // Retry-After aside
    t += s(30);
    job(&mut f, t);
    f.complete_page(h, limited(None), t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(4))); // backoff 4
    t += s(4);
    job(&mut f, t);
    f.complete_page(h, Outcome::Ok { elapsed: ms(0) }, t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(2))); // backoff halves to 2
}

#[test]
fn a_bot_check_doubles_the_wait_and_counts_as_a_failure() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for i in 0..10 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let check = Outcome::Check { elapsed: ms(0) };
    let mut t = t0 + s(1);
    for wait in [2, 4, 8] {
        job(&mut f, t);
        f.complete_page(h, check, t);
        assert!(
            matches!(f.next(t), Next::WaitUntil(x) if x == t + s(wait)),
            "{wait}"
        );
        assert_eq!(f.delay(h), s(wait));
        t += s(wait);
    }
    // An ordinary page in between: the failures start again, the wait halves.
    job(&mut f, t);
    f.complete_page(h, Outcome::Ok { elapsed: ms(0) }, t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(4)));
    t += s(4);
    for _ in 0..4 {
        job(&mut f, t);
        f.complete_page(h, check, t);
        t += s(600);
    }
    assert_eq!(f.stats().dead_hosts, 0, "four in a row");
    job(&mut f, t);
    f.complete_page(h, check, t);
    assert_eq!(
        f.stats().dead_hosts,
        1,
        "five in a row: dropped like a dead site"
    );
    assert_eq!(f.stats().dropped_dead, 1, "the tenth page");
    assert!(matches!(f.next(t + s(600)), Next::Done));
}

#[test]
fn checks_without_end_never_overflow_the_backoff() {
    let t0 = Instant::now();
    let mut f = frontier(FrontierConfig {
        max_host_failures: u32::MAX,
        ..cfg()
    });
    for i in 0..41 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0 + s(1);
    for _ in 0..40 {
        job(&mut f, t);
        f.complete_page(h, Outcome::Check { elapsed: ms(0) }, t);
        assert_eq!(f.delay(h), f.delay(h).min(s(600)));
        t += s(600);
    }
}

#[test]
fn site_crawl_delay_is_never_cut_by_backoff_cap() {
    let t0 = Instant::now();
    let mut f = frontier(cfg()); // max_backoff = 600 s
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let Job::Robots { host, .. } = job(&mut f, t0) else {
        panic!()
    };
    let txt = b"User-agent: *\nCrawl-delay: 3600\n";
    let rules = RobotsRules::from_response(200, txt, "mccrawl");
    f.complete_robots(host, rules, ms(0), t0);
    let t = t0 + s(3600);
    job(&mut f, t);
    f.complete_page(host, Outcome::Ok { elapsed: ms(0) }, t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(3600)));
}

#[test]
fn empty_frontier_is_done() {
    let mut f = frontier(cfg());
    assert!(f.is_done());
    assert!(matches!(f.next(Instant::now()), Next::Done));
    f.push(e("https://a.com/1", 0), Instant::now());
    assert!(!f.is_done());
}

// ---------- robots.txt, page caps and dead hosts ----------

#[test]
fn crawl_delay_from_robots() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    let Job::Robots { host, .. } = job(&mut f, t0) else {
        panic!()
    };
    let txt = b"User-agent: *\nCrawl-delay: 3\n";
    f.complete_robots(
        host,
        RobotsRules::from_response(200, txt, "mccrawl"),
        ms(0),
        t0,
    );
    assert!(matches!(f.next(t0), Next::WaitUntil(t) if t == t0 + s(3)));
}

#[test]
fn disallowed_urls_are_dropped() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/private/x", 0), t0);
    f.push(e("https://a.com/ok", 1), t0);
    let Job::Robots { host, .. } = job(&mut f, t0) else {
        panic!()
    };
    let txt = b"User-agent: *\nDisallow: /private\n";
    f.complete_robots(
        host,
        RobotsRules::from_response(200, txt, "mccrawl"),
        ms(0),
        t0,
    );
    assert_eq!(page_url(job(&mut f, t0 + s(1))), "https://a.com/ok");
    assert_eq!(f.stats().dropped_disallowed, 1);
}

#[test]
fn per_host_cap_drops_the_rest() {
    let t0 = Instant::now();
    let mut f = frontier(FrontierConfig {
        per_host_cap: 2,
        ..cfg()
    });
    for i in 0..3 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0;
    for _ in 0..2 {
        fetch_once(&mut f, h, &mut t, Outcome::Ok { elapsed: ms(0) });
    }
    assert!(matches!(f.next(t + s(1)), Next::Done));
    assert_eq!(f.stats().dropped_cap, 1);
}

#[test]
fn host_dies_after_consecutive_failures() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for i in 0..10 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0;
    for _ in 0..5 {
        fetch_once(&mut f, h, &mut t, Outcome::NetworkError);
    }
    assert!(matches!(f.next(t + s(1)), Next::Done));
    assert_eq!(f.stats().dead_hosts, 1);
    assert_eq!(f.stats().dropped_dead, 5);
}

#[test]
fn robots_unreachable_retries_with_backoff_then_gives_up() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    let mut t = t0;
    for wait in [60, 120] {
        let Job::Robots { host, .. } = job(&mut f, t) else {
            panic!("expected robots")
        };
        f.complete_robots(host, RobotsRules::Unreachable, ms(0), t);
        assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(wait)));
        t += s(wait);
    }
    let Job::Robots { host, .. } = job(&mut f, t) else {
        panic!()
    };
    f.complete_robots(host, RobotsRules::Unreachable, ms(0), t);
    assert!(matches!(f.next(t), Next::Done)); // no Page job was ever issued
    assert_eq!(f.stats().dropped_dead, 1);
}

#[test]
fn a_released_job_costs_its_host_nothing() {
    // Pages: 3 failures in a row, then 10 fetches given back (the crawler's network was down).
    // The 4th real failure leaves the host alive and the 5th kills it; the cap never noticed
    // the 10.
    let t0 = Instant::now();
    let mut f = frontier(FrontierConfig {
        per_host_cap: 5,
        ..cfg()
    });
    f.push(e("https://a.com/0", 0), t0);
    let h = allow(&mut f, t0);
    let mut t = t0;
    for _ in 0..3 {
        t += s(1);
        let Job::Page { entry, .. } = job(&mut f, t) else {
            panic!()
        };
        f.complete_page(h, Outcome::NetworkError, t);
        f.requeue(entry, t);
    }
    for _ in 0..10 {
        t += s(1);
        let Job::Page { host, entry } = job(&mut f, t) else {
            panic!()
        };
        assert_eq!(entry.url.as_str(), "https://a.com/0");
        f.release(host, t);
        // The host's usual delay still applies.
        assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(1)));
    }
    assert_eq!(f.stats().queued, 1);
    t += s(1);
    let Job::Page { entry, .. } = job(&mut f, t) else {
        panic!()
    };
    f.complete_page(h, Outcome::NetworkError, t);
    assert_eq!(f.stats().dead_hosts, 0, "3 + 1 failures");
    f.requeue(entry, t);
    fetch_once(&mut f, h, &mut t, Outcome::NetworkError);
    assert_eq!((f.stats().dead_hosts, f.stats().dropped_cap), (1, 0));

    // robots.txt: given back more often than the 3 attempts allowed, and still asked for.
    let mut f = frontier(cfg());
    f.push(e("https://b.com/1", 0), t0);
    let mut t = t0;
    for _ in 0..5 {
        let Job::Robots { host, .. } = job(&mut f, t) else {
            panic!("expected robots")
        };
        f.release(host, t);
        assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(1)));
        t += s(1);
    }
    allow(&mut f, t);
    assert_eq!(page_url(job(&mut f, t + s(1))), "https://b.com/1");
    assert_eq!(f.stats().dead_hosts, 0);
}

// ---------- edge cases ----------

#[test]
fn url_pushed_while_host_is_downloading_waits_its_turn() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    let h = allow(&mut f, t0);
    let t1 = t0 + s(1);
    job(&mut f, t1); // a.com/1 in flight
    f.push(e("https://a.com/2", 0), t1);
    assert!(matches!(f.next(t1), Next::Idle)); // never a second request to a.com
    f.complete_page(h, Outcome::Ok { elapsed: ms(0) }, t1);
    assert!(matches!(f.next(t1), Next::WaitUntil(t) if t == t1 + s(1)));
    assert_eq!(page_url(job(&mut f, t1 + s(1))), "https://a.com/2");
}

#[test]
fn within_a_host_best_priority_first_then_oldest_first() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/deep", 2), t0);
    f.push(e("https://a.com/a", 0), t0);
    f.push(e("https://a.com/b", 0), t0);
    let h = allow(&mut f, t0);
    let mut t = t0;
    for want in ["https://a.com/a", "https://a.com/b", "https://a.com/deep"] {
        t += s(1);
        assert_eq!(page_url(job(&mut f, t)), want);
        f.complete_page(h, Outcome::Ok { elapsed: ms(0) }, t);
    }
}

#[test]
fn one_slow_host_does_not_hold_up_others() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for u in [
        "https://a.com/1",
        "https://a.com/2",
        "https://b.com/1",
        "https://b.com/2",
    ] {
        f.push(e(u, 0), t0);
    }
    allow(&mut f, t0);
    allow(&mut f, t0);
    let t = t0 + s(1);
    let jobs = [job(&mut f, t), job(&mut f, t)];
    for j in jobs {
        let Job::Page { host, .. } = j else { panic!() };
        let outcome = if f.host_name(host) == "a.com" {
            Outcome::RateLimited {
                elapsed: ms(0),
                retry_after: Some(s(3600)),
            }
        } else {
            Outcome::Ok { elapsed: ms(0) }
        };
        f.complete_page(host, outcome, t);
    }
    assert_eq!(page_url(job(&mut f, t + s(1))), "https://b.com/2");
    assert!(matches!(f.next(t + s(2)), Next::WaitUntil(x) if x == t + s(3600)));
}

#[test]
fn requeued_retry_is_fetched_again() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    let h = allow(&mut f, t0);
    let Job::Page { entry, .. } = job(&mut f, t0 + s(1)) else {
        panic!()
    };
    f.complete_page(h, Outcome::NetworkError, t0 + s(1));
    let retry = UrlEntry {
        retries: entry.retries + 1,
        ..entry
    };
    f.requeue(retry, t0 + s(1));
    let Job::Page { entry, .. } = job(&mut f, t0 + s(2)) else {
        panic!()
    };
    assert_eq!((entry.url.as_str(), entry.retries), ("https://a.com/1", 1));
}

#[test]
fn server_errors_count_toward_death_but_a_success_resets_the_count() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for i in 0..20 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0;
    let err = Outcome::ServerError { elapsed: ms(0) };
    for _ in 0..4 {
        fetch_once(&mut f, h, &mut t, err);
    }
    fetch_once(&mut f, h, &mut t, Outcome::Ok { elapsed: ms(0) });
    for _ in 0..4 {
        fetch_once(&mut f, h, &mut t, err);
    }
    assert_eq!(f.stats().dead_hosts, 0); // never 5 in a row
    fetch_once(&mut f, h, &mut t, err);
    assert_eq!(f.stats().dead_hosts, 1);
    assert_eq!(f.stats().dropped_dead, 10);
    assert!(matches!(f.next(t + s(1)), Next::Done));
}

#[test]
fn urls_for_a_dead_host_are_dropped() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    for i in 0..5 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    let h = allow(&mut f, t0);
    let mut t = t0;
    for _ in 0..5 {
        fetch_once(&mut f, h, &mut t, Outcome::NetworkError);
    }
    assert!(f.push(e("https://a.com/new", 0), t)); // a new URL, so accepted...
    f.requeue(e("https://a.com/0", 0), t); // ...but both it and a retry are dropped
    let st = f.stats();
    assert_eq!((st.dead_hosts, st.dropped_dead, st.queued), (1, 2, 0));
    assert!(matches!(f.next(t + s(1)), Next::Done));
}

#[test]
fn robots_unreachable_then_recovers_keeps_queued_urls() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    let Job::Robots { host, .. } = job(&mut f, t0) else {
        panic!()
    };
    f.complete_robots(host, RobotsRules::Unreachable, ms(0), t0);
    assert!(matches!(f.next(t0 + s(59)), Next::WaitUntil(_))); // nothing before the 60 s retry
    allow(&mut f, t0 + s(60));
    assert_eq!(page_url(job(&mut f, t0 + s(61))), "https://a.com/1");
}

#[test]
fn robots_refetched_after_24h_and_new_rules_apply() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let h = allow(&mut f, t0);
    let mut t = t0;
    fetch_once(&mut f, h, &mut t, Outcome::Ok { elapsed: ms(0) });
    let later = t0 + s(DAY + 1);
    assert!(
        matches!(job(&mut f, later), Job::Robots { .. }),
        "stale robots.txt must be refetched before the next page"
    );
    let deny = RobotsRules::from_response(200, b"User-agent: *\nDisallow: /\n", "mccrawl");
    f.complete_robots(h, deny, ms(0), later);
    assert!(matches!(f.next(later + s(1)), Next::Done));
    assert_eq!(f.stats().dropped_disallowed, 1);
}

#[test]
fn retry_after_is_capped_at_24h_and_never_overflows() {
    let t0 = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let h = allow(&mut f, t0);
    let t = t0 + s(1);
    job(&mut f, t);
    let hostile = Outcome::RateLimited {
        elapsed: ms(0),
        retry_after: Some(Duration::MAX),
    };
    f.complete_page(h, hostile, t);
    assert!(matches!(f.next(t), Next::WaitUntil(x) if x == t + s(DAY)));
}

#[test]
fn urls_without_a_host_are_rejected() {
    let mut f = frontier(cfg());
    let mail = UrlEntry::seed(Url::parse("mailto:a@b.c").unwrap());
    assert!(!f.push(mail, Instant::now()));
    assert!(f.is_done());
    assert_eq!(f.stats().hosts, 0);
}

#[test]
fn child_entries_go_one_level_deeper() {
    let parent = e("https://a.com/p", 2);
    let url = Url::parse("https://a.com/c").unwrap();
    let c = UrlEntry::child(url.clone(), &parent, Arc::from("https://a.com/p"));
    assert_eq!(
        (c.depth, c.priority, c.retries, c.redirect_hops),
        (3, -3, 0, 0)
    );
    assert_eq!(c.parent.as_deref(), Some("https://a.com/p"));
    let deepest = UrlEntry {
        depth: u16::MAX,
        ..parent
    };
    let c = UrlEntry::child(url, &deepest, Arc::from("x"));
    assert_eq!(c.depth, u16::MAX); // saturates instead of overflowing
}

// ---------- links picked at random ----------

fn exploring(share: f64) -> FrontierConfig {
    FrontierConfig {
        explore: share,
        ..cfg()
    }
}

/// Fetches the next page, however long that takes.
fn visit(f: &mut Frontier, t: &mut Instant) -> UrlEntry {
    loop {
        match f.next(*t) {
            Next::Job(Job::Robots { host, .. }) => {
                f.complete_robots(host, RobotsRules::AllowAll, ms(0), *t)
            }
            Next::Job(Job::Page { host, entry }) => {
                f.complete_page(host, Outcome::Ok { elapsed: ms(0) }, *t);
                return entry;
            }
            Next::WaitUntil(u) => *t = u,
            next => panic!("{next:?}"),
        }
    }
}

#[test]
fn a_tenth_of_the_fetches_goes_to_links_picked_at_random() {
    let mut t = Instant::now();
    let mut f = frontier(exploring(0.1));
    f.push(e("https://seed.com/", 0), t);
    // Every page has 40 new links on hosts of their own, the later ones worth ever less.
    let (mut picked, mut places, mut worth) = (0, [0; 4], 0);
    const PAGES: usize = 5000;
    for page in 0..PAGES {
        t += s(1); // a picked link's site has its robots.txt fetched first
        let entry = visit(&mut f, &mut t);
        if entry.priority == LOTTERY {
            picked += 1;
            let host = entry.url.host_str().unwrap();
            let link: usize = host[1..host.find('-').unwrap()].parse().unwrap();
            places[link / 10] += 1;
            worth += usize::from(entry.depth > 50);
        }
        for link in 0..40 {
            let depth = if link % 2 == 0 { 1 } else { 100 };
            f.push(e(&format!("https://l{link}-{page}.com/"), depth), t);
        }
    }
    let share = picked as f64 / PAGES as f64;
    assert!((0.09..=0.101).contains(&share), "{share}");
    // Fair: neither the place on the page nor the priority matters (about 122 and 243 each).
    assert!(places.iter().all(|p| (85..=160).contains(p)), "{places:?}");
    assert!((200..=290).contains(&worth), "{worth} of {picked}");
}

#[test]
fn nothing_is_picked_at_random_unless_asked() {
    let mut t = Instant::now();
    let mut f = frontier(cfg());
    f.push(e("https://seed.com/", 0), t);
    visit(&mut f, &mut t);
    for i in 0..200 {
        f.push(e(&format!("https://a{i}.com/"), 1), t);
    }
    assert_eq!(drain_priorities(&mut f, &mut t), [-1; 200]);
}

#[test]
fn seeds_and_redirects_are_not_picked_at_random() {
    let mut t = Instant::now();
    let mut f = frontier(exploring(1.0));
    // Before the first fetch, not even a link.
    f.push(e("https://seed.com/", 0), t);
    f.push(e("https://early.com/", 1), t);
    assert_eq!(visit(&mut f, &mut t).priority, 0);
    // Now every link would be.
    let redirect = |u: &str, priority: i32| UrlEntry {
        priority,
        redirect_hops: 1,
        ..e(u, 1)
    };
    f.push(redirect("https://moved.com/", -1), t);
    f.push(e("https://seed2.com/", 0), t);
    f.push(redirect("https://prize-moved.com/", LOTTERY), t);
    f.push(e("https://link.com/", 1), t);
    let mut got: Vec<_> = (0..5)
        .map(|_| visit(&mut f, &mut t))
        .map(|e| (e.url.host_str().unwrap().to_owned(), e.priority))
        .collect();
    got.sort();
    let want = [
        ("early.com", -1),
        ("link.com", LOTTERY),
        ("moved.com", -1),
        ("prize-moved.com", LOTTERY), // as the link that led there
        ("seed2.com", 0),
    ];
    assert_eq!(got, want.map(|(host, p)| (host.to_owned(), p)));
}

#[test]
fn a_fetch_given_back_counts_once_toward_the_random_share() {
    let mut t = Instant::now();
    let mut f = frontier(exploring(1.0));
    f.push(e("https://seed.com/", 0), t);
    visit(&mut f, &mut t);
    // One fetch, three links picked: two ahead. Fetching one of them makes it one.
    (0..3).for_each(|i| _ = f.push(e(&format!("https://a{i}.com/"), 1), t));
    for _ in 0..5 {
        loop {
            match f.next(t) {
                Next::Job(Job::Page { host, .. }) => break f.release(host, t),
                Next::Job(Job::Robots { host, .. }) => {
                    f.complete_robots(host, RobotsRules::AllowAll, ms(0), t)
                }
                Next::WaitUntil(u) => t = u,
                next => panic!("{next:?}"),
            }
        }
    }
    visit(&mut f, &mut t);
    f.push(e("https://late.com/", 1), t);
    assert_eq!(drain_priorities(&mut f, &mut t), [LOTTERY, LOTTERY, -1]);
}

fn drain_priorities(f: &mut Frontier, t: &mut Instant) -> Vec<i32> {
    let n = f.stats().queued;
    (0..n).map(|_| visit(f, t).priority).collect()
}

#[test]
fn a_restored_frontier_remembers_how_many_links_it_picked() {
    // Six fetches and four links picked before the save, one of them retried three times and one
    // redirected: two behind. Either count lost, or a retry or the redirect counted, shows.
    let path = url_file();
    let mut t = Instant::now();
    let mut f = Frontier::new(exploring(1.0), Journal::create(&path).unwrap());
    f.push(e("https://seed.com/", 0), t);
    visit(&mut f, &mut t);
    for i in 0..4 {
        f.push(e(&format!("https://a{i}.com/"), 1), t);
    }
    let first = visit(&mut f, &mut t); // 2 fetches, 4 picked: no more for now
    let hop = UrlEntry {
        url: Url::parse("https://moved.com/").unwrap(),
        redirect_hops: 1,
        ..first
    };
    f.push(hop, t);
    let retried = visit(&mut f, &mut t);
    for retries in 1..=3 {
        f.requeue(
            UrlEntry {
                retries,
                ..retried.clone()
            },
            t,
        );
    }
    for _ in 0..3 {
        assert_eq!(visit(&mut f, &mut t).priority, LOTTERY);
    }
    let saved = save(&mut f, t);
    drop(f);
    let check = |more: usize| {
        // Each look at the save needs its own copy of the URL file: restoring goes on writing it.
        let copy = url_file();
        std::fs::copy(&path, &copy).unwrap();
        let mut t = t;
        let mut f = restore(exploring(1.0), &copy, &saved, s(0), t);
        visit(&mut f, &mut t); // 7 fetches: 3 behind
        for i in 0..more {
            f.push(e(&format!("https://b{i}.com/"), 1), t);
        }
        visit(&mut f, &mut t); // 8 fetches
        f.push(e("https://last.com/", 1), t);
        std::fs::remove_file(&copy).unwrap();
        loop {
            let entry = visit(&mut f, &mut t);
            if entry.url.host_str() == Some("last.com") {
                return entry.priority;
            }
        }
    };
    assert_eq!(check(3), LOTTERY); // 7 picked of 8
    assert_eq!(check(4), -1); // 8 picked of 8
    std::fs::remove_file(&path).unwrap();
}

// ---------- saved and restored ----------

/// Takes every page there is, one host after the other, and returns them in order.
fn drain(f: &mut Frontier, mut t: Instant) -> Vec<String> {
    let mut pages = Vec::new();
    loop {
        match f.next(t) {
            Next::Job(Job::Robots { host, .. }) => {
                f.complete_robots(host, RobotsRules::AllowAll, ms(0), t)
            }
            Next::Job(Job::Page { host, entry }) => {
                f.complete_page(host, Outcome::Ok { elapsed: ms(0) }, t);
                pages.push(format!("{} {} {:?}", entry.url, entry.depth, entry.parent));
            }
            Next::WaitUntil(u) => t = u,
            Next::Idle | Next::Done => return pages,
        }
    }
}

#[test]
fn a_restored_frontier_goes_on_exactly_where_it_was() {
    let t0 = Instant::now();
    let path = url_file();
    let cfg = FrontierConfig {
        per_host_cap: 40,
        ..cfg()
    };
    let mut f = Frontier::new(cfg.clone(), Journal::create(&path).unwrap());
    let parent: Arc<str> = Arc::from("https://p.com/");
    for i in 0..60u16 {
        let child = UrlEntry {
            parent: Some(parent.clone()),
            ..e(&format!("https://h{}.com/{i}", i % 2), i * 7 % 5)
        };
        assert!(f.push(child, t0));
    }
    f.push(e("https://dead.com/1", 0), t0);
    // Both hosts get robots.txt and two pages; one more page each is in flight at the save.
    let mut t = t0;
    let mut busy = Vec::new();
    while busy.len() < 2 {
        match f.next(t) {
            Next::Job(Job::Robots { host, url }) => {
                let dead = url.host_str() == Some("dead.com");
                let rules = if dead {
                    RobotsRules::Unreachable
                } else {
                    RobotsRules::AllowAll
                };
                f.complete_robots(host, rules, ms(0), t);
            }
            Next::Job(Job::Page { host, .. }) if t < t0 + s(3) => {
                f.complete_page(host, Outcome::Ok { elapsed: ms(0) }, t)
            }
            Next::Job(Job::Page { entry, .. }) => busy.push(entry.url.to_string()),
            Next::WaitUntil(u) => t = u,
            Next::Idle | Next::Done => panic!("too early"),
        }
    }
    let saved = save(&mut f, t);
    // What happens after the save is forgotten.
    let Next::WaitUntil(_) = f.next(t) else {
        panic!()
    };
    f.push(e("https://h0.com/late", 0), t);
    f.push(e("https://new.com/", 0), t);
    drop(f);

    let mut f = restore(cfg.clone(), &path, &saved, s(0), t);
    let st = f.stats();
    assert_eq!((st.hosts, st.dead_hosts, st.queued), (3, 0, 60 - 4 + 1));
    // Known URLs are still known, the forgotten ones aren't.
    assert!(!f.push(e("https://h0.com/0", 0), t));
    assert!(f.push(e("https://new.com/", 0), t));
    let got = drain(&mut f, t);
    // The two in flight come first again, then each host's URLs: shallow first, then oldest.
    let of = |host: &str, list: &[String]| -> Vec<String> {
        let mine = list.iter().filter(|u| u.contains(host));
        mine.cloned().collect()
    };
    for h in 0..2u16 {
        let mut want: Vec<(u16, u16)> = (0..60)
            .filter(|i| i % 2 == h)
            .map(|i| (i * 7 % 5, i))
            .collect();
        want.sort();
        let want: Vec<String> = want[2..]
            .iter()
            .map(|(d, i)| format!("https://h{h}.com/{i} {d} Some(\"https://p.com/\")"))
            .collect();
        let got = of(&format!("//h{h}.com"), &got);
        assert_eq!(got, want);
        assert!(
            got[0].starts_with(
                busy.iter()
                    .find(|u| u.contains(&format!("//h{h}.")))
                    .unwrap()
            )
        );
    }
    assert_eq!(f.stats().queued, 0);
    drop(f);

    // With a cap of 10, the 2 pages fetched before the save count and the ones in flight don't.
    let cfg = FrontierConfig {
        per_host_cap: 10,
        ..cfg
    };
    let mut f = restore(cfg, &path, &saved, s(0), t);
    let got = drain(&mut f, t);
    assert_eq!((of("//h0.", &got).len(), of("//h1.", &got).len()), (8, 8));
    assert_eq!(f.stats().dropped_cap, 2 * 20);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_restored_host_waits_what_is_left_and_at_least_its_usual_delay() {
    let t0 = Instant::now();
    let path = url_file();
    let mut f = Frontier::new(cfg(), Journal::create(&path).unwrap());
    f.push(e("https://a.com/1", 0), t0);
    f.push(e("https://a.com/2", 0), t0);
    let Job::Robots { host, .. } = job(&mut f, t0) else {
        panic!()
    };
    let slow = RobotsRules::from_response(200, b"User-agent: *\nCrawl-delay: 7", "mccrawl");
    f.complete_robots(host, slow, ms(0), t0);
    let t = t0 + s(7);
    job(&mut f, t);
    let outcome = Outcome::RateLimited {
        elapsed: ms(0),
        retry_after: Some(s(100)),
    };
    f.complete_page(host, outcome, t);
    f.push(e("https://b.com/1", 0), t); // never contacted
    let saved = save(&mut f, t + s(10));
    drop(f);
    // a.com asked for 100 s, of which 90 are left; its usual delay is 14 s, Crawl-delay doubled
    // by the 429. b.com gets the minimum.
    let now = Instant::now() + s(5000);
    for (away, want) in [(0, 90), (30, 60), (76, 14), (80, 14), (100_000, 14)] {
        let mut f = restore(cfg(), &path, &saved, s(away), now);
        let waits = |f: &mut Frontier, t| match f.next(t) {
            Next::WaitUntil(t) => t - now,
            other => panic!("{away}: {other:?}"),
        };
        assert_eq!(waits(&mut f, now), s(1), "b.com after {away}");
        assert!(matches!(job(&mut f, now + s(1)), Job::Robots { .. }));
        assert_eq!(waits(&mut f, now + s(1)), s(want), "a.com after {away}");
        // Its rules are fetched again before any page.
        let j = job(&mut f, now + s(want));
        assert!(matches!(j, Job::Robots { url, .. } if url.host_str() == Some("a.com")));
    }
    // A save can't make it wait forever, or overflow the clock.
    let forever = saved.replace("\"wait_ms\":90000", &format!("\"wait_ms\":{}", u64::MAX));
    assert_ne!(forever, saved);
    let mut f = restore(cfg(), &path, &forever, s(0), now);
    job(&mut f, now + s(1));
    assert!(matches!(f.next(now + s(1)), Next::WaitUntil(t) if t == now + s(DAY)));
    drop(f);
    // Nor can it be about a host the URL file doesn't have.
    let other = serde_json::from_str(&saved.replace("a.com", "c.com")).unwrap();
    let e = Frontier::restore(cfg(), &path, &other, s(0), now).err();
    assert!(e.unwrap().to_string().contains("nothing from c.com"));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_restored_host_keeps_its_failures_and_backoff_and_stays_dead() {
    let t0 = Instant::now();
    let path = url_file();
    let mut f = Frontier::new(cfg(), Journal::create(&path).unwrap());
    let restart = |f: Frontier, t: Instant| {
        let mut f = f;
        let saved = save(&mut f, t);
        drop(f);
        restore(cfg(), &path, &saved, s(0), t)
    };
    for i in 0..20 {
        f.push(e(&format!("https://a.com/{i}"), 0), t0);
    }
    // Two 429s: the delay is 4 s, and after a restart the next good answer halves it to 2 s.
    let mut h = allow(&mut f, t0);
    let mut t = t0 + s(1);
    let limited = Outcome::RateLimited {
        elapsed: ms(0),
        retry_after: None,
    };
    for wait in [2, 4] {
        job(&mut f, t);
        f.complete_page(h, limited, t);
        t += s(wait);
    }
    f = restart(f, t);
    assert!(matches!(f.next(t), Next::WaitUntil(u) if u == t + s(4)));
    t += s(4);
    h = allow(&mut f, t);
    t += s(1);
    job(&mut f, t);
    f.complete_page(h, Outcome::Ok { elapsed: ms(0) }, t);
    assert!(matches!(f.next(t), Next::WaitUntil(u) if u == t + s(2)));
    // 5 failures in a row end it, restarts or not. 3 pages are over, so 12 + 5 are left...
    for left in (0..5).rev() {
        f = restart(f, t);
        t += s(DAY);
        h = allow(&mut f, t);
        t += s(1);
        job(&mut f, t);
        f.complete_page(h, Outcome::NetworkError, t);
        assert_eq!(f.stats().dead_hosts, usize::from(left == 0), "{left} left");
    }
    // ...and the 12 are dropped, once. So is a URL found later.
    assert_eq!((f.stats().queued, f.stats().dropped_dead), (0, 12));
    f.push(e("https://a.com/late", 0), t);
    for _ in 0..2 {
        f = restart(f, t);
        assert!(!f.push(e("https://a.com/late", 0), t), "forgotten");
        assert!(matches!(f.next(t + s(DAY)), Next::Done));
        let st = f.stats();
        assert_eq!((st.dead_hosts, st.queued, st.dropped_dead), (1, 0, 13));
    }
    drop(f);
    std::fs::remove_file(&path).unwrap();

    // robots.txt can't be reached: 3 attempts, restarts or not.
    let path = url_file();
    let mut f = Frontier::new(cfg(), Journal::create(&path).unwrap());
    f.push(e("https://b.com/", 0), t0);
    let mut t = t0;
    for attempt in 1..=3 {
        let Job::Robots { host, .. } = job(&mut f, t) else {
            panic!()
        };
        f.complete_robots(host, RobotsRules::Unreachable, ms(0), t);
        assert_eq!(f.stats().dead_hosts, usize::from(attempt == 3));
        let saved = save(&mut f, t);
        drop(f);
        f = restore(cfg(), &path, &saved, s(0), t);
        t += s(600);
    }
    std::fs::remove_file(&path).unwrap();
}

// ---------- randomized check of the politeness rules ----------
//
// Thousands of random operations (push, next, complete, retry, time jumps, saves, crashes)
// against a small model of what the rules allow. Fixed seeds, so every run replays the same operations.

/// xorshift64: tiny deterministic PRNG.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const SIM_HOSTS: u64 = 12;

/// `h7.com` → 7
fn host_num(url: &Url) -> u64 {
    let host = url.host_str().unwrap();
    host[1..host.find('.').unwrap()].parse().unwrap()
}

/// Host 0, 4, 8: disallow /private. Host 1, 5, 9: Crawl-delay 2. Others: allow all.
fn sim_robots(n: u64) -> &'static [u8] {
    match n % 4 {
        0 => b"User-agent: *\nDisallow: /private\n",
        1 => b"User-agent: *\nCrawl-delay: 2\n",
        _ => b"User-agent: *\nAllow: /\n",
    }
}

fn sim_crawl_delay(n: u64) -> Duration {
    if n % 4 == 1 { s(2) } else { Duration::ZERO }
}

/// What the rules say, tracked independently of the frontier.
#[derive(Clone, Default)]
struct Model {
    busy: HashSet<HostId>,
    earliest: HashMap<HostId, Instant>,
    /// The wait after its last response, without `Retry-After`.
    usual: HashMap<HostId, Duration>,
    robots_ok: HashSet<HostId>,
    robots_fails: HashMap<HostId, u32>,
    page_fails: HashMap<HostId, u32>,
    dead: HashSet<HostId>,
    pages: HashMap<HostId, u32>,
    dispatched_pages: u64,
    accepted: u64,
    requeued: u64,
}

struct Sim {
    f: Frontier,
    cfg: FrontierConfig,
    m: Model,
    rng: Rng,
    now: Instant,
    in_flight: Vec<Job>,
    urls: PathBuf,
    /// The last save, with the model as of then and the time.
    saved: Option<(String, Model, Instant)>,
    crashes: u32,
}

impl Sim {
    fn save(&mut self) {
        let mut m = self.m.clone();
        // What is in flight will have to be done again.
        for j in &self.in_flight {
            if let Job::Page { host, .. } = j {
                *m.pages.get_mut(host).unwrap() -= 1;
                m.dispatched_pages -= 1;
            }
        }
        m.busy.clear();
        m.robots_ok.clear();
        self.saved = Some((save(&mut self.f, self.now), m, self.now));
    }

    /// Back to the last save, some time later. Everything since never happened, except that any
    /// host may have been contacted just now.
    fn crash(&mut self) {
        let Some((saved, m, at)) = &self.saved else {
            return;
        };
        self.now += ms(self.rng.below(5000));
        self.f = frontier(self.cfg.clone()); // the old one lets go of its file
        self.f = restore(
            self.cfg.clone(),
            &self.urls,
            saved,
            self.now - *at,
            self.now,
        );
        self.m = m.clone();
        for host in 0..self.f.stats().hosts as HostId {
            let usual = self.m.usual.get(&host).copied().unwrap_or_default();
            let again = self.now + usual.max(self.cfg.min_delay);
            let earliest = self.m.earliest.entry(host).or_insert(again);
            *earliest = again.max(*earliest);
        }
        self.in_flight.clear();
        self.crashes += 1;
    }

    fn push_random(&mut self) {
        let n = self.rng.below(SIM_HOSTS);
        let path = if self.rng.below(4) == 0 {
            format!("/private/{}", self.rng.below(10))
        } else {
            format!("/p/{}", self.rng.below(60))
        };
        let depth = self.rng.below(5) as u16;
        if self
            .f
            .push(e(&format!("https://h{n}.com{path}"), depth), self.now)
        {
            self.m.accepted += 1;
        }
    }

    /// Ask for the next job and check whatever comes back against the model.
    fn next(&mut self) -> Next {
        let next = self.f.next(self.now);
        match &next {
            Next::Job(j) => self.check_dispatch(j),
            Next::WaitUntil(t) => assert!(*t > self.now, "WaitUntil in the past"),
            Next::Idle => assert!(!self.in_flight.is_empty(), "Idle with nothing in flight"),
            Next::Done => assert!(self.in_flight.is_empty() && self.f.is_done(), "early Done"),
        }
        next
    }

    fn check_dispatch(&mut self, j: &Job) {
        let host = match j {
            Job::Robots { host, .. } | Job::Page { host, .. } => *host,
        };
        let m = &mut self.m;
        let name = self.f.host_name(host).to_owned();
        assert!(!m.dead.contains(&host), "{name}: job for a dead host");
        assert!(m.busy.insert(host), "{name}: two requests in flight");
        if let Some(&t) = m.earliest.get(&host) {
            assert!(
                self.now >= t,
                "{name}: contacted {:?} too early",
                t - self.now
            );
        }
        if let Job::Page { entry, .. } = j {
            assert!(
                m.robots_ok.contains(&host),
                "{name}: page before robots.txt"
            );
            let private = entry.url.path().starts_with("/private");
            assert!(
                !(private && host_num(&entry.url).is_multiple_of(4)),
                "{name}: fetched a disallowed URL"
            );
            let pages = m.pages.entry(host).or_default();
            *pages += 1;
            assert!(*pages <= self.cfg.per_host_cap, "{name}: over the page cap");
            m.dispatched_pages += 1;
        }
    }

    fn complete(&mut self, j: Job) {
        let (cfg, m, now) = (&self.cfg, &mut self.m, self.now);
        match j {
            Job::Robots { host, url } => {
                m.busy.remove(&host);
                let n = host_num(&url);
                let elapsed = ms(self.rng.below(300));
                if self.rng.below(5) == 0 {
                    m.robots_ok.remove(&host);
                    let fails = m.robots_fails.entry(host).or_default();
                    *fails += 1;
                    if *fails >= cfg.max_robots_attempts {
                        m.dead.insert(host);
                    } else {
                        let wait = cfg.robots_retry * 2u32.pow(*fails - 1);
                        m.earliest.insert(host, now + wait);
                    }
                    self.f
                        .complete_robots(host, RobotsRules::Unreachable, elapsed, now);
                } else {
                    m.robots_fails.remove(&host);
                    m.robots_ok.insert(host);
                    let base = sim_crawl_delay(n)
                        .max(cfg.min_delay)
                        .max(elapsed.mul_f64(cfg.delay_factor));
                    m.earliest.insert(host, now + base);
                    m.usual.insert(host, base);
                    let rules = RobotsRules::from_response(200, sim_robots(n), "mccrawl");
                    self.f.complete_robots(host, rules, elapsed, now);
                }
            }
            Job::Page { host, entry } => {
                m.busy.remove(&host);
                let n = host_num(&entry.url);
                let elapsed = ms(self.rng.below(500));
                let roll = self.rng.below(10);
                let retry_after = (self.rng.below(2) == 0).then(|| s(self.rng.below(20)));
                let outcome = match roll {
                    0..=5 => Outcome::Ok { elapsed },
                    6 => Outcome::RateLimited {
                        elapsed,
                        retry_after,
                    },
                    7 => Outcome::ServerError { elapsed },
                    8 => Outcome::Check { elapsed },
                    _ => Outcome::NetworkError,
                };
                let fails = m.page_fails.entry(host).or_default();
                let (elapsed, wait) = match outcome {
                    Outcome::Ok { elapsed } => {
                        *fails = 0;
                        (elapsed, Duration::ZERO)
                    }
                    Outcome::RateLimited { elapsed, .. } => {
                        (elapsed, retry_after.unwrap_or_default())
                    }
                    // A check's doubled wait only adds to this lower bound.
                    Outcome::ServerError { elapsed } | Outcome::Check { elapsed } => {
                        *fails += 1;
                        (elapsed, Duration::ZERO)
                    }
                    Outcome::NetworkError => {
                        *fails += 1;
                        (Duration::ZERO, Duration::ZERO)
                    }
                };
                if *fails >= cfg.max_host_failures {
                    m.dead.insert(host);
                }
                let base = sim_crawl_delay(n)
                    .max(cfg.min_delay)
                    .max(elapsed.mul_f64(cfg.delay_factor));
                m.earliest.insert(host, now + base.max(wait));
                m.usual.insert(host, base);
                self.f.complete_page(host, outcome, now);
                if matches!(outcome, Outcome::NetworkError) && entry.retries < 2 {
                    let retry = UrlEntry {
                        retries: entry.retries + 1,
                        ..entry
                    };
                    self.f.requeue(retry, now);
                    m.requeued += 1;
                }
            }
        }
    }

    fn complete_random(&mut self) {
        let i = self.rng.below(self.in_flight.len() as u64) as usize;
        let j = self.in_flight.swap_remove(i);
        self.complete(j);
    }
}

fn simulate(seed: u64) -> FrontierStats {
    let cfg = FrontierConfig {
        min_delay: s(1),
        delay_factor: 2.0,
        per_host_cap: 25,
        max_backoff: s(60),
        max_host_failures: 5,
        robots_retry: s(10),
        max_robots_attempts: 3,
        explore: 0.2, // links picked at random move their hosts up
    };
    let urls = url_file();
    let mut sim = Sim {
        f: Frontier::new(cfg.clone(), Journal::create(&urls).unwrap()),
        cfg,
        m: Model::default(),
        rng: Rng(seed),
        now: Instant::now(),
        in_flight: Vec::new(),
        urls,
        saved: None,
        crashes: 0,
    };

    // Random phase: URLs keep arriving while jobs start and finish in random order.
    for _ in 0..5_000 {
        match sim.rng.below(200) {
            0..=3 => sim.save(),
            4 => sim.crash(),
            _ => {}
        }
        match sim.rng.below(10) {
            0..=1 => sim.push_random(),
            2..=4 if !sim.in_flight.is_empty() => sim.complete_random(),
            5 => sim.now += ms(sim.rng.below(3000)),
            _ => match sim.next() {
                Next::Job(j) => sim.in_flight.push(j),
                Next::WaitUntil(t) if sim.in_flight.is_empty() || sim.rng.below(2) == 0 => {
                    sim.now = t
                }
                _ => {}
            },
        }
    }

    // Drain: no new URLs; finish everything until the frontier says Done.
    let mut done = false;
    for _ in 0..1_000_000 {
        if !sim.in_flight.is_empty() {
            sim.complete_random();
            continue;
        }
        match sim.next() {
            Next::Job(j) => sim.in_flight.push(j),
            Next::WaitUntil(t) => sim.now = t,
            Next::Idle => unreachable!("checked in Sim::next"),
            Next::Done => {
                done = true;
                break;
            }
        }
    }
    assert!(done, "seed {seed}: never reached Done");

    // Every URL is accounted for: fetched, or dropped for a counted reason. Nothing lost or doubled.
    let st = sim.f.stats();
    let m = &sim.m;
    assert_eq!(st.queued, 0, "seed {seed}");
    assert_eq!(st.dead_hosts, m.dead.len(), "seed {seed}");
    assert_eq!(
        m.dispatched_pages + st.dropped_disallowed + st.dropped_cap + st.dropped_dead,
        m.accepted + m.requeued,
        "seed {seed}: URLs lost or duplicated"
    );
    assert!(m.dispatched_pages > 0, "seed {seed}: fetched nothing");
    assert!(sim.crashes > 5, "seed {seed}: {} crashes", sim.crashes);
    std::fs::remove_file(&sim.urls).unwrap();
    st
}

#[test]
fn random_operations_never_break_politeness_or_lose_urls() {
    let mut total = FrontierStats::default();
    for seed in 1..=25u64 {
        let st = simulate(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        total.dead_hosts += st.dead_hosts;
        total.dropped_disallowed += st.dropped_disallowed;
        total.dropped_cap += st.dropped_cap;
        total.dropped_dead += st.dropped_dead;
    }
    // The simulation must actually reach every rule it claims to check.
    assert!(total.dead_hosts > 0, "{total:?}");
    assert!(total.dropped_disallowed > 0, "{total:?}");
    assert!(total.dropped_cap > 0, "{total:?}");
    assert!(total.dropped_dead > 0, "{total:?}");
    eprintln!("simulation coverage: {total:?}");
}
