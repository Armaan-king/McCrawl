//! One crawl split between several worker processes. Every site has one owner, picked by a hash
//! of its name, so "one request per site at a time" holds across the whole crawl without any
//! coordination. A worker that finds a link to another worker's site sends it there over TCP,
//! as one JSON line per URL; the owner drops the ones it has seen.

use std::{io, net::SocketAddr, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinSet,
};
use url::Url;
use xxhash_rust::xxh3::xxh3_64;

use crate::{frontier::UrlEntry, urlnorm::host_key};

/// Most URLs a reader hands over at once.
const BATCH: usize = 1024;
/// Batches waiting for the scheduler. Past that the readers wait, and TCP slows the senders.
const EVENTS: usize = 64;
/// Bytes gathered before a write, and the read buffer.
const BUFFER: usize = 1 << 16;

/// The worker that fetches everything from `host`.
pub fn owner(host: &str, workers: usize) -> usize {
    (xxh3_64(host.as_bytes()) % workers as u64) as usize
}

// -----------------------------------------------------------------------------

#[derive(Debug)]
pub enum Event {
    /// URLs on this worker's sites, found by another worker.
    Urls(Vec<UrlEntry>),
    /// The connection to another worker broke, so URLs may be missing.
    Lost(String),
}

// -----------------------------------------------------------------------------

/// One worker's connections to all the others. `sent` and `received` count URLs: once every
/// worker is idle and the totals are equal, none are on their way and the crawl is over.
pub struct Mesh {
    index: usize,
    /// By worker; `None` for this one. The channels have no limit, because a scheduler waiting
    /// for a peer that waits for it would hang both.
    // ponytail: so a peer that reads slowly costs memory here; it only hashes and queues.
    peers: Vec<Option<mpsc::UnboundedSender<Vec<UrlEntry>>>>,
    events: mpsc::Receiver<Event>,
    pub sent: u64,
    pub received: u64,
    /// The socket tasks; they end with the mesh.
    _tasks: JoinSet<()>,
}

// -----------------------------------------------------------------------------

impl Mesh {
    /// Connects worker `index` to the others. `addrs` are every worker's listeners, in order,
    /// already bound. A connection opens with `token`, so nothing else on this machine can feed
    /// URLs to the crawl.
    pub async fn connect(
        listener: TcpListener,
        index: usize,
        addrs: &[SocketAddr],
        token: &str,
    ) -> io::Result<Self> {
        let (tx, events) = mpsc::channel(EVENTS);
        let mut tasks = JoinSet::new();
        tasks.spawn(accept(listener, token.to_owned(), tx.clone()));
        let mut peers = Vec::with_capacity(addrs.len());
        for (i, addr) in addrs.iter().enumerate() {
            if i == index {
                peers.push(None);
                continue;
            }
            let mut out = TcpStream::connect(addr).await?;
            out.set_nodelay(true)?;
            out.write_all(format!("{token} {index}\n").as_bytes())
                .await?;
            let (send, batches) = mpsc::unbounded_channel();
            tasks.spawn(write_to(i, out, batches, tx.clone()));
            peers.push(Some(send));
        }
        Ok(Self {
            index,
            peers,
            events,
            sent: 0,
            received: 0,
            _tasks: tasks,
        })
    }

    // -------------------------------------------------------------------------

    pub fn index(&self) -> usize {
        self.index
    }

    // -------------------------------------------------------------------------

    pub fn workers(&self) -> usize {
        self.peers.len()
    }

    // -------------------------------------------------------------------------

    /// Whether `url` is on one of this worker's sites (or on none: then it is nobody's).
    pub fn owns(&self, url: &Url) -> bool {
        self.owner_of(url) == self.index
    }

    // -------------------------------------------------------------------------

    fn owner_of(&self, url: &Url) -> usize {
        host_key(url).map_or(self.index, |h| owner(h, self.workers()))
    }

    // -------------------------------------------------------------------------

    /// Sends the URLs on other workers' sites to them and returns the rest.
    pub fn route(&mut self, urls: Vec<UrlEntry>) -> Vec<UrlEntry> {
        let mut by_owner = vec![Vec::new(); self.workers()];
        for entry in urls {
            by_owner[self.owner_of(&entry.url)].push(entry);
        }
        let mine = std::mem::take(&mut by_owner[self.index]);
        for (peer, batch) in self.peers.iter().zip(by_owner) {
            if let Some(peer) = peer
                && !batch.is_empty()
            {
                self.sent += batch.len() as u64;
                let _ = peer.send(batch); // a broken connection was reported as `Lost`
            }
        }
        mine
    }

    // -------------------------------------------------------------------------

    /// The next event. Cancel-safe.
    pub async fn recv(&mut self) -> Event {
        match self.events.recv().await {
            Some(event) => {
                if let Event::Urls(urls) = &event {
                    self.received += urls.len() as u64;
                }
                event
            }
            None => std::future::pending().await, // never: the accept task holds a sender
        }
    }
}

// -----------------------------------------------------------------------------

async fn accept(listener: TcpListener, token: String, events: mpsc::Sender<Event>) {
    let mut readers = JoinSet::new();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                readers.spawn(read_from(stream, token.clone(), events.clone()));
            }
            // Out of sockets, most likely: wait for one instead of spinning.
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
        while readers.try_join_next().is_some() {}
    }
}

// -----------------------------------------------------------------------------

/// Reads one peer's URLs until it hangs up.
async fn read_from(stream: TcpStream, token: String, events: mpsc::Sender<Event>) {
    let mut input = BufReader::with_capacity(BUFFER, stream);
    let mut line = String::new();
    // A stranger (a port scanner, another program) doesn't know the token: hang up on it, after
    // a few bytes at most.
    let hello = (&mut input).take(128).read_line(&mut line).await;
    let peer = line
        .strip_prefix(&token)
        .and_then(|rest| rest.trim().parse::<usize>().ok());
    let (Ok(_), Some(peer)) = (hello, peer) else {
        return;
    };
    let mut urls = Vec::new();
    loop {
        line.clear();
        let problem = match input.read_line(&mut line).await {
            Ok(0) => return,
            Ok(_) => match serde_json::from_str(&line) {
                Ok(entry) => {
                    urls.push(entry);
                    None
                }
                Err(e) => Some(e.to_string()),
            },
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = problem {
            let _ = events.send(lost(peer, &e)).await;
            return;
        }
        // Hand over what there is as soon as no whole line is left in the buffer.
        let full = urls.len() >= BATCH || !input.buffer().contains(&b'\n');
        if full
            && events
                .send(Event::Urls(std::mem::take(&mut urls)))
                .await
                .is_err()
        {
            return;
        }
    }
}

// -----------------------------------------------------------------------------

/// Writes the batches for one peer, gathering small ones while more are waiting.
async fn write_to(
    peer: usize,
    mut out: TcpStream,
    mut batches: mpsc::UnboundedReceiver<Vec<UrlEntry>>,
    events: mpsc::Sender<Event>,
) {
    let mut buf = Vec::new();
    while let Some(batch) = batches.recv().await {
        for entry in &batch {
            serde_json::to_writer(&mut buf, entry).expect("a URL entry is always valid JSON");
            buf.push(b'\n');
        }
        if buf.len() >= BUFFER || batches.is_empty() {
            if let Err(e) = out.write_all(&buf).await {
                let _ = events.send(lost(peer, &e.to_string())).await;
                return;
            }
            buf.clear();
        }
    }
}

// -----------------------------------------------------------------------------

fn lost(peer: usize, why: &str) -> Event {
    Event::Lost(format!("lost the connection to worker {peer}: {why}"))
}
