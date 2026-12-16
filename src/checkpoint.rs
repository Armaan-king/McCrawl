//! Saves of a running crawl (`checkpoint.json`), which `--resume` carries on from. A save is one
//! exact moment: the files that only grow (rows, WARC, URLs) count up to the lengths it holds,
//! and whatever a crash left after them is cut off.

use std::{
    fs::{self, File},
    io::{self, ErrorKind, Write as _},
    path::Path,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    crawler::{BoxError, CrawlConfig},
    frontier::FrontierState,
    metrics::{self, Tally},
    store::Mark,
};

const FILE: &str = "checkpoint.json";
/// The frontier's URL file, next to it.
pub const URLS: &str = "queue.jsonl";

#[derive(Serialize, Deserialize)]
pub struct Checkpoint {
    pub config: CrawlConfig,
    pub workers: usize,
    /// `None` for the whole of a split crawl: each worker saves its own part, in its directory.
    pub state: Option<State>,
}

// -----------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
pub struct State {
    /// Unix milliseconds.
    pub saved_at: u64,
    /// Budget used, without the fetches in flight: their URLs are still queued.
    pub spent: u64,
    pub usage: Usage,
    pub tally: Tally,
    pub frontier: FrontierState,
    pub store: Mark,
}

// -----------------------------------------------------------------------------

/// What a crawl has taken so far, over all its runs.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub wall: Duration,
    pub cpu_secs: Option<f64>,
    pub peak_rss_mb: Option<f64>,
}

// -----------------------------------------------------------------------------

impl Usage {
    /// With this process's share added, which has been crawling since `started`.
    pub fn and_now(&self, started: Instant) -> Self {
        let either = |f: fn(f64, f64) -> f64, a: Option<f64>, b: Option<f64>| {
            a.zip(b).map(|(a, b)| f(a, b)).or(a).or(b)
        };
        Self {
            wall: self.wall + started.elapsed(),
            cpu_secs: either(|a, b| a + b, self.cpu_secs, metrics::cpu_secs()),
            peak_rss_mb: either(f64::max, self.peak_rss_mb, metrics::peak_rss_mb()),
        }
    }
}

// -----------------------------------------------------------------------------

/// Replaces the last save in one step, so a crash at any moment leaves one or the other whole.
pub fn write(dir: &Path, save: &Checkpoint) -> io::Result<()> {
    let new = dir.join("checkpoint.json.tmp");
    let mut file = File::create(&new)?;
    file.write_all(&serde_json::to_vec(save)?)?;
    file.sync_all()?;
    fs::rename(new, dir.join(FILE))
}

// -----------------------------------------------------------------------------

pub fn load(dir: &Path) -> Result<Checkpoint, BoxError> {
    let shown = dir.display();
    let json = fs::read(dir.join(FILE)).map_err(|e| match e.kind() {
        ErrorKind::NotFound if dir.join("report.json").exists() => {
            format!("the crawl in {shown} has finished: there is nothing to resume")
        }
        ErrorKind::NotFound => format!("there is no saved crawl in {shown}"),
        _ => format!("can't read the save in {shown}: {e}"),
    })?;
    serde_json::from_slice(&json)
        .map_err(|e| format!("the save in {shown} is unreadable: {e}").into())
}

// -----------------------------------------------------------------------------

/// The settings and the number of workers of the crawl saved in `dir`, ready to carry it on.
pub fn resume(dir: &Path) -> Result<(CrawlConfig, usize), BoxError> {
    let save = load(dir)?;
    if save.workers > 1 && save.state.is_some() {
        let shown = dir.display();
        return Err(format!(
            "{shown} is one worker's part of a crawl: resume the directory it is in"
        )
        .into());
    }
    let cfg = CrawlConfig {
        out_dir: dir.to_owned(), // it may have been moved
        resume: true,
        ..save.config
    };
    Ok((cfg, save.workers))
}

// -----------------------------------------------------------------------------

/// The crawl is over: its save goes first, so a crash in between leaves nothing half there.
pub fn remove(dir: &Path) -> io::Result<()> {
    for name in [FILE, URLS] {
        gone(fs::remove_file(dir.join(name)))?;
    }
    Ok(())
}

// -----------------------------------------------------------------------------

/// Removing a file that isn't there is fine.
pub fn gone(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
