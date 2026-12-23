//! A crawl split between worker processes (`--workers N`). The coordinator, which is the process
//! the user started, runs N copies of the program as `mccrawl worker`, tells them about each
//! other, adds up their progress, and ends the crawl when all of them are idle and no URL is on
//! its way between them. It talks to each worker in JSON lines over its stdin and stdout; the
//! URLs go directly from worker to worker (`shard`).

use std::{
    fs,
    future::Future,
    hash::{BuildHasher, Hasher, RandomState},
    io::{self, Write as _},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::pin,
    process::Stdio,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, watch},
    task::JoinSet,
    time::MissedTickBehavior,
};

use crate::{
    checkpoint::{self, Checkpoint},
    crawler::{self, BoxError, CrawlConfig, Order, PROGRESS_EVERY, Worker},
    frontier::FrontierStats,
    guesser::Guesser,
    metrics::{Links, Progress, Report, Tally, Totals},
    render::{self, Renderer},
    shard::Mesh,
    store::StoreSummary,
};

#[derive(Serialize, Deserialize)]
enum ToWorker {
    /// Always first.
    Start(Box<Start>),
    /// Every worker's address, in order. The crawl begins.
    Peers(Vec<SocketAddr>),
    Order(Order),
}

// -----------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Start {
    /// This worker's share: see `share`.
    cfg: CrawlConfig,
    index: usize,
    /// What connections between workers open with.
    token: String,
}

// -----------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
enum FromWorker {
    Listening(SocketAddr),
    Progress(Box<Progress>),
    Done(Box<Totals>),
    Failed(String),
}

// -----------------------------------------------------------------------------

/// What the coordinator learns about a worker.
enum News {
    Said(FromWorker),
    /// It's gone, with this exit status. If it never said how it ended, it crashed.
    Exited(String),
}

// -----------------------------------------------------------------------------

/// Finds the end of a split crawl, with Mattern's four-counter method. The workers are polled in
/// rounds, and one look at each isn't enough: a worker that said it was idle may have been sent
/// a URL before the next one was asked. So after a round in which everyone is idle and as many
/// URLs arrived as were sent, there is another, which starts once all the answers are in. If
/// that one finds the same, with nothing sent in between, then nothing was on its way.
#[derive(Default)]
pub struct Rounds {
    /// The poll being answered; `Links::poll` in the answers.
    number: u64,
    /// The URLs sent so far, if the round before found everything quiet.
    quiet: Option<u64>,
}

// -----------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Answers are missing, or there is work left: carry on, and start a round in a while.
    Wait,
    /// Looks over: start this round at once to make sure.
    Ask(u64),
    Over,
}

// -----------------------------------------------------------------------------

impl Rounds {
    fn answered(&self, latest: &[Links]) -> bool {
        latest.iter().all(|l| l.poll == self.number)
    }

    // -------------------------------------------------------------------------

    /// The next round's number, or `None` while this one still lacks an answer.
    pub fn next(&mut self, latest: &[Links]) -> Option<u64> {
        let ready = self.answered(latest);
        self.number += u64::from(ready);
        ready.then_some(self.number)
    }

    // -------------------------------------------------------------------------

    /// To be called once after each answer, with every worker's latest.
    pub fn judge(&mut self, latest: &[Links]) -> Verdict {
        if !self.answered(latest) {
            return Verdict::Wait;
        }
        let sent: u64 = latest.iter().map(|l| l.sent).sum();
        let received: u64 = latest.iter().map(|l| l.received).sum();
        let quiet = (latest.iter().all(|l| l.idle) && sent == received).then_some(sent);
        let before = std::mem::replace(&mut self.quiet, quiet);
        if quiet.is_none() {
            return Verdict::Wait;
        }
        if quiet == before {
            return Verdict::Over;
        }
        self.number += 1;
        Verdict::Ask(self.number)
    }
}

// -----------------------------------------------------------------------------

/// One worker as the coordinator sees it.
struct Member {
    stdin: ChildStdin,
    latest: Progress,
    totals: Option<Totals>,
    failed: bool,
}

// -----------------------------------------------------------------------------

/// `crawler::run` with `workers` processes, started from `exe` (this program). `cfg`'s budget,
/// slots and rate are for all of them together. Worker `i` writes into `out_dir/worker-i`, and
/// `out_dir/report.json` adds them all up. If a worker crashes or fails, the others are stopped
/// gracefully and the error names it; they don't save again, so that all the saves are from the
/// same moment, and the crawl can be resumed.
// ponytail: a crash in the fraction of a second in which the workers save leaves one save newer
// than the others, and the links sent in between are lost. Keeping two saves each would fix it.
pub async fn run(
    cfg: CrawlConfig,
    workers: usize,
    exe: &Path,
    shutdown: impl Future<Output = ()>,
) -> Result<Report, BoxError> {
    check(&cfg, workers).await?;
    let started = Instant::now();
    let token = token();
    let (tx, mut news) = mpsc::channel(workers * 4);
    // Dropping these tasks kills the workers, so an early return leaves none behind.
    let mut listeners = JoinSet::new();
    let mut team = Vec::with_capacity(workers);
    for index in 0..workers {
        let (mut child, mut stdin, stdout) = spawn(exe, crawler::cores_each(workers))
            .map_err(|e| format!("can't start worker {index}: {e}"))?;
        let start = ToWorker::Start(Box::new(Start {
            cfg: share(&cfg, index, workers),
            index,
            token: token.clone(),
        }));
        let sent = stdin.write_all(line(&start).as_bytes()).await;
        if let Err(e) = sent {
            let _ = child.start_kill();
            return Err(format!("can't start worker {index}: {e}").into());
        }
        listeners.spawn(listen(index, child, stdout, tx.clone()));
        team.push(Member {
            stdin,
            latest: Progress::default(),
            totals: None,
            failed: false,
        });
    }
    drop(tx);

    let mut addrs = vec![None; workers];
    let mut running = workers;
    // Every worker knows the others; they are crawling.
    let mut begun = false;
    let mut stopping = false;
    // `Finish` was sent.
    let mut ending = false;
    let mut rounds = Rounds::default();
    // A crash is the cause, a failure may be its effect (a lost connection).
    let (mut crash, mut failure): (Option<String>, Option<String>) = (None, None);
    let mut tick = tokio::time::interval(PROGRESS_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut saves = tokio::time::interval(cfg.save_every);
    saves.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut shutdown = pin!(shutdown);

    while running > 0 {
        tokio::select! {
            Some((i, what)) = news.recv() => match what {
                News::Said(FromWorker::Listening(addr)) => {
                    addrs[i] = Some(addr);
                    if let Some(all) = addrs.iter().copied().collect::<Option<Vec<_>>>() {
                        begun = true;
                        begin(&cfg, workers)?;
                        tell(&mut team, &ToWorker::Peers(all)).await;
                        if stopping {
                            tell(&mut team, &ToWorker::Order(Order::Stop)).await;
                        }
                    }
                }
                News::Said(FromWorker::Progress(p)) => {
                    team[i].latest = *p;
                    if !ending {
                        let order = match rounds.judge(&links(&team)) {
                            Verdict::Wait => None,
                            Verdict::Ask(round) => Some(Order::Poll(round)),
                            Verdict::Over => Some(Order::Finish),
                        };
                        ending = order == Some(Order::Finish);
                        if ending && stopping {
                            tell(&mut team, &ToWorker::Order(Order::Save)).await;
                        }
                        if let Some(order) = order {
                            tell(&mut team, &ToWorker::Order(order)).await;
                        }
                    }
                }
                News::Said(FromWorker::Done(totals)) => team[i].totals = Some(*totals),
                News::Said(FromWorker::Failed(why)) => {
                    team[i].failed = true;
                    failure.get_or_insert(format!("worker {i} failed: {why}"));
                }
                News::Exited(status) => {
                    running -= 1;
                    if team[i].totals.is_none() && !team[i].failed {
                        crash.get_or_insert(format!("worker {i} crashed ({status})"));
                    }
                }
            },
            () = &mut shutdown, if !stopping => {
                stopping = true;
                if begun {
                    tell(&mut team, &ToWorker::Order(Order::Stop)).await;
                }
            }
            _ = saves.tick(), if begun && !ending => {
                tell(&mut team, &ToWorker::Order(Order::Save)).await;
            }
            _ = tick.tick(), if begun => {
                if !ending && let Some(round) = rounds.next(&links(&team)) {
                    tell(&mut team, &ToWorker::Order(Order::Poll(round))).await;
                }
                if let Some(tx) = &cfg.progress {
                    tx.send_replace(sum(&team, started));
                }
            }
        }
        if !ending && (crash.is_some() || failure.is_some()) {
            if !begun {
                break; // nothing has been fetched or written yet
            }
            ending = true;
            tell(&mut team, &ToWorker::Order(Order::Stop)).await;
            tell(&mut team, &ToWorker::Order(Order::Finish)).await;
        }
    }
    if let Some(why) = crash.or(failure) {
        return Err(format!("{why}, so the crawl was stopped").into());
    }
    if let Some(tx) = &cfg.progress {
        tx.send_replace(sum(&team, started));
    }
    // This process's own CPU and memory count too.
    let own = Tally::default();
    let mut all = own.totals(
        started.elapsed(),
        FrontierStats::default(),
        StoreSummary::default(),
    );
    for totals in team.into_iter().filter_map(|m| m.totals) {
        all.add(totals);
    }
    let report = all.report();
    crawler::write_report(&cfg, workers, None, &report)?;
    if !stopping {
        checkpoint::remove(&cfg.out_dir)?;
        for index in 0..workers {
            checkpoint::remove(&worker_dir(&cfg, index))?;
        }
    }
    Ok(report)
}

// -----------------------------------------------------------------------------

/// Makes the output directory resumable, or clears away the report of the run that was stopped.
fn begin(cfg: &CrawlConfig, workers: usize) -> io::Result<()> {
    if cfg.resume {
        return checkpoint::gone(fs::remove_file(cfg.out_dir.join("report.json")));
    }
    fs::create_dir_all(&cfg.out_dir)?;
    let config = CrawlConfig {
        progress: None,
        ..cfg.clone()
    };
    let save = Checkpoint {
        config,
        workers,
        state: None,
    };
    checkpoint::write(&cfg.out_dir, &save)
}

// -----------------------------------------------------------------------------

fn worker_dir(cfg: &CrawlConfig, index: usize) -> PathBuf {
    cfg.out_dir.join(format!("worker-{index}"))
}

// -----------------------------------------------------------------------------

/// Refuses bad settings and an output directory that holds an earlier crawl, before anything
/// starts.
async fn check(cfg: &CrawlConfig, workers: usize) -> Result<(), BoxError> {
    crawler::validate(cfg)?;
    if workers == 0 {
        return Err("a crawl needs at least 1 worker".into());
    }
    if cfg.concurrency < workers {
        return Err(format!(
            "{workers} workers need at least {workers} slots; there are {}",
            cfg.concurrency
        )
        .into());
    }
    crawler::validate(&share(cfg, 0, workers))
        .map_err(|e| format!("split between {workers} workers: {e}"))?;
    for name in ["pages.jsonl", "report.json", "worker-0"] {
        if !cfg.resume && cfg.out_dir.join(name).exists() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
    }
    // Each worker loads it again; a broken one is refused here once, not by every worker.
    if let Some(dir) = &cfg.guesser {
        Guesser::load(dir).map_err(|e| format!("link guesser: {e}"))?;
    }
    // And each starts a browser: one that can't start is found here, before anything is written.
    if cfg.render > 0 {
        Renderer::start(1, &cfg.user_agent, render::LIMIT).await?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------

/// Worker `index`'s part of the crawl: an even share of the budget, the slots and the rate.
fn share(cfg: &CrawlConfig, index: usize, workers: usize) -> CrawlConfig {
    // What doesn't divide evenly goes to the first workers, one each.
    let part = |total: u64| {
        let n = workers as u64;
        total / n + u64::from((index as u64) < total % n)
    };
    CrawlConfig {
        out_dir: worker_dir(cfg, index),
        budget: part(cfg.budget),
        concurrency: part(cfg.concurrency as u64) as usize,
        max_rate: cfg.max_rate.map(|r| r / workers as f64),
        // Each worker has a browser of its own, with at least one tab.
        render: match cfg.render {
            0 => 0,
            tabs => (part(tabs as u64) as usize).max(1),
        },
        progress: None,
        ..cfg.clone()
    }
}

// -----------------------------------------------------------------------------

/// 128 random bits in hex, from the keys the standard library seeds its hash maps with.
fn token() -> String {
    let half = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", half(), half())
}

// -----------------------------------------------------------------------------

fn spawn(exe: &Path, threads: usize) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    let mut command = Command::new(exe);
    command
        .arg("worker")
        .env("TOKIO_WORKER_THREADS", threads.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    // Ctrl-C in a terminal goes to the whole process group. In groups of their own the workers
    // don't get it, so it is the coordinator that stops them, in order.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let pipes = child.stdin.take().zip(child.stdout.take());
    let (stdin, stdout) = pipes.ok_or_else(|| io::Error::other("no pipes to the worker"))?;
    Ok((child, stdin, stdout))
}

// -----------------------------------------------------------------------------

/// Passes on everything worker `index` says, and then that it exited.
async fn listen(
    index: usize,
    mut child: Child,
    stdout: ChildStdout,
    tx: mpsc::Sender<(usize, News)>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(text)) = lines.next_line().await {
        let said = serde_json::from_str(&text)
            .unwrap_or_else(|e| FromWorker::Failed(format!("it sent an unreadable line: {e}")));
        if tx.send((index, News::Said(said))).await.is_err() {
            return;
        }
    }
    let status = match child.wait().await {
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    };
    let _ = tx.send((index, News::Exited(status))).await;
}

// -----------------------------------------------------------------------------

/// Tells every worker. One that has died is noticed by its exit, not here.
async fn tell(team: &mut [Member], message: &ToWorker) {
    let line = line(message);
    for member in team {
        let _ = member.stdin.write_all(line.as_bytes()).await;
    }
}

// -----------------------------------------------------------------------------

fn line(message: &impl Serialize) -> String {
    serde_json::to_string(message).expect("a message is always valid JSON") + "\n"
}

// -----------------------------------------------------------------------------

fn links(team: &[Member]) -> Vec<Links> {
    team.iter().map(|m| m.latest.links).collect()
}

// -----------------------------------------------------------------------------

fn sum(team: &[Member], started: Instant) -> Progress {
    let parts: Vec<Progress> = team.iter().map(|m| m.latest.clone()).collect();
    Progress::sum(&parts, started.elapsed())
}

// -----------------------------------------------------------------------------

/// The hidden `mccrawl worker` command: one worker, run by the coordinator over stdin and stdout.
pub async fn worker() {
    let end = match work().await {
        Ok(totals) => FromWorker::Done(Box::new(totals)),
        Err(e) => FromWorker::Failed(e.to_string()),
    };
    say(&end);
}

// -----------------------------------------------------------------------------

async fn work() -> Result<Totals, BoxError> {
    let (mut setup, orders) = read_stdin();
    let Some(ToWorker::Start(start)) = setup.recv().await else {
        return Err("`mccrawl worker` is started by `mccrawl crawl --workers`".into());
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    say(&FromWorker::Listening(listener.local_addr()?));
    let Some(ToWorker::Peers(addrs)) = setup.recv().await else {
        return Err("the coordinator is gone".into());
    };
    let mesh = Mesh::connect(listener, start.index, &addrs, &start.token).await?;
    let (tx, mut rx) = watch::channel(Progress::default());
    let show = tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let p = rx.borrow_and_update().clone();
            say(&FromWorker::Progress(Box::new(p)));
        }
    });
    let cfg = CrawlConfig {
        progress: Some(tx),
        ..start.cfg
    };
    let result = crawler::run_worker(cfg, Worker { mesh, orders }).await;
    let _ = show.await; // it ends once `run_worker` has dropped the sender
    result
}

// -----------------------------------------------------------------------------

/// Reads the coordinator's messages on a plain thread (tokio's stdin would keep the process from
/// exiting), sorted into what comes before the crawl and the orders during it. Both channels
/// close if the coordinator goes away, which stops the crawl gracefully.
fn read_stdin() -> (
    mpsc::UnboundedReceiver<ToWorker>,
    mpsc::UnboundedReceiver<Order>,
) {
    let (setup_tx, setup) = mpsc::unbounded_channel();
    let (orders_tx, orders) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut stopping = false;
        for line in io::stdin().lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(ToWorker::Order(order)) => {
                    stopping |= order == Order::Stop;
                    let _ = orders_tx.send(order);
                }
                Ok(message) => {
                    let _ = setup_tx.send(message);
                }
                Err(_) => break,
            }
        }
        // The coordinator waits for its workers unless a second Ctrl-C made it quit at once.
        if stopping {
            std::process::exit(130);
        }
    });
    (setup, orders)
}

// -----------------------------------------------------------------------------

/// Tells the coordinator. If it's gone, nobody is listening, and stdin closing says so.
fn say(message: &FromWorker) {
    let mut out = io::stdout().lock();
    let _ = out
        .write_all(line(message).as_bytes())
        .and_then(|()| out.flush());
}
