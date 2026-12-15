//! The links between workers: who owns a site, and URLs arriving at their owner unchanged.

use mccrawl::frontier::UrlEntry;
use mccrawl::shard::{Event, Mesh, owner};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn entry(url: &str) -> UrlEntry {
    UrlEntry::seed(Url::parse(url).unwrap())
}

/// `n` connected workers in this process, and their addresses.
async fn meshes(n: usize) -> (Vec<Mesh>, Vec<SocketAddr>) {
    let mut listeners = Vec::new();
    for _ in 0..n {
        listeners.push(TcpListener::bind("127.0.0.1:0").await.unwrap());
    }
    let addrs: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
    let mut all = Vec::new();
    for (i, l) in listeners.into_iter().enumerate() {
        all.push(Mesh::connect(l, i, &addrs, TOKEN).await.unwrap());
    }
    (all, addrs)
}

async fn next(mesh: &mut Mesh) -> Event {
    tokio::time::timeout(Duration::from_secs(5), mesh.recv())
        .await
        .expect("no event")
}

/// The next `n` URLs, in order.
async fn urls(mesh: &mut Mesh, n: usize) -> Vec<UrlEntry> {
    let mut got = Vec::new();
    while got.len() < n {
        match next(mesh).await {
            Event::Urls(urls) => got.extend(urls),
            Event::Lost(why) => panic!("{why}"),
        }
    }
    got
}

/// A host that worker `index` of `n` owns.
fn host_of(index: usize, n: usize) -> String {
    (0..)
        .map(|i| format!("site{i}.test"))
        .find(|h| owner(h, n) == index)
        .unwrap()
}

#[test]
fn every_site_has_one_owner_and_they_are_spread_evenly() {
    // Pinned: a crawl resumed by a later build must find the same owners.
    let golden = ["example.com", "doc.rust-lang.org", "h0.mock", "127.0.0.1"];
    assert_eq!(golden.map(|h| owner(h, 4)), [3, 1, 1, 0]);
    assert_eq!(owner("anything", 1), 0);
    for n in [2, 3, 4, 7, 16] {
        let mut sites = vec![0usize; n];
        for i in 0..20_000 {
            sites[owner(&format!("h{i}.mock"), n)] += 1;
        }
        let even = 20_000 / n;
        assert!(
            sites.iter().all(|&s| s.abs_diff(even) < even / 8),
            "{n} workers: {sites:?}"
        );
    }
}

#[tokio::test]
async fn urls_reach_their_owner_unchanged() {
    let (mut all, _) = meshes(2).await;
    let (mine, theirs) = (host_of(0, 2), host_of(1, 2));
    let parent = entry("http://parent.test/?q=1&b=%E2%82%AC");
    let mut child = UrlEntry::child(
        Url::parse(&format!("https://{theirs}:8443/a/%22b%5C/ü?x=\"1\"&y=%0A")).unwrap(),
        &parent,
        Arc::from(parent.url.as_str()),
    );
    (child.retries, child.redirect_hops, child.depth) = (1, 4, u16::MAX);
    child.priority = i32::MIN;
    let own = entry(&format!("http://{mine}/"));
    let hostless = entry("data:text/plain,x");
    assert!(all[0].owns(&own.url) && !all[0].owns(&child.url));
    assert!(all[0].owns(&hostless.url) && all[1].owns(&hostless.url));

    // This worker's own URLs come back; the other one's travel.
    let kept = all[0].route(vec![own.clone(), child.clone(), hostless.clone()]);
    assert_eq!(kept, [own, hostless]);
    assert_eq!(urls(&mut all[1], 1).await, [child]);
    assert_eq!((all[0].sent, all[0].received), (1, 0));
    assert_eq!((all[1].sent, all[1].received), (0, 1));
    assert_eq!((all[1].index(), all[1].workers()), (1, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_urls_between_three_workers_arrive_once_and_in_order() {
    let (all, _) = meshes(3).await;
    let pages = 100_000;
    // Everyone finds the same links, in pages of 1 to 700, and must end up with its own sites'
    // links from each of the other two.
    let links: Vec<UrlEntry> = (0..pages)
        .map(|i| entry(&format!("http://site{}.test/{i}", i % 997)))
        .collect();
    let mut tasks = Vec::new();
    for (i, mut mesh) in all.into_iter().enumerate() {
        let links = links.clone();
        tasks.push(tokio::spawn(async move {
            let mut kept = Vec::new();
            let (mut from, mut size) = (0, 1);
            while from < links.len() {
                let to = (from + size).min(links.len());
                kept.extend(mesh.route(links[from..to].to_vec()));
                (from, size) = (to, size % 700 + 1);
            }
            let want: Vec<UrlEntry> = links
                .into_iter()
                .filter(|e| owner(e.url.host_str().unwrap(), 3) == i)
                .collect();
            assert_eq!(kept, want, "worker {i} kept the wrong URLs");
            let got = urls(&mut mesh, want.len() * 2).await;
            // Two senders' streams, interleaved: each is in order.
            let mut at = [0, 0];
            for e in got {
                let k = (0..2)
                    .find(|&k| want.get(at[k]) == Some(&e))
                    .unwrap_or_else(|| panic!("worker {i}: {} out of order", e.url));
                at[k] += 1;
            }
            assert_eq!(at, [want.len(); 2]);
            (mesh, kept.len() as u64)
        }));
    }
    let mut counts = (0, 0);
    let mut meshes = Vec::new(); // dropping one early would cut the others off
    for t in tasks {
        let (mesh, kept) = t.await.unwrap();
        assert_eq!(mesh.sent, pages as u64 - kept);
        counts = (counts.0 + mesh.sent, counts.1 + mesh.received);
        meshes.push(mesh);
    }
    assert_eq!(counts, (2 * pages as u64, 2 * pages as u64));
}

#[tokio::test]
async fn strangers_are_hung_up_on() {
    let (mut all, addrs) = meshes(2).await;
    let url = "{\"url\":\"http://evil.test/\",\"depth\":0,\"priority\":0,\"parent\":null,\
               \"retries\":0,\"redirect_hops\":0}\n";
    let wrong = [
        "GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_owned(),
        format!("{} 0\n{url}", TOKEN.replace('0', "1")),
        format!("{TOKEN}\n{url}"),
        format!("{TOKEN} x\n{url}"),
        "x".repeat(1 << 20), // never a newline
        "\u{0}\n".into(),
    ];
    for hello in wrong {
        let mut s = TcpStream::connect(addrs[0]).await.unwrap();
        let _ = s.write_all(hello.as_bytes()).await; // may be cut off midway
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "kept {:?} connected", &hello[..9]);
        assert!(rest.is_empty());
    }
    // One that says nothing keeps nobody waiting.
    let _silent = TcpStream::connect(addrs[0]).await.unwrap();
    let real = entry(&format!("http://{}/", host_of(0, 2)));
    assert!(all[1].route(vec![real.clone()]).is_empty());
    assert_eq!(urls(&mut all[0], 1).await, [real]);
    assert_eq!(all[0].received, 1);
}

#[tokio::test]
async fn a_broken_connection_is_reported() {
    // A peer that has gone: the next URLs for it can't be delivered.
    let (mut all, _) = meshes(2).await;
    drop(all.pop());
    let theirs = format!("http://{}/", host_of(1, 2));
    let mesh = &mut all[0];
    let why = loop {
        // The first write after the peer left may still be accepted by the kernel.
        mesh.route(vec![entry(&theirs)]);
        let event = tokio::time::timeout(Duration::from_millis(50), mesh.recv()).await;
        if let Ok(Event::Lost(why)) = event {
            break why;
        }
    };
    assert!(
        why.starts_with("lost the connection to worker 1: "),
        "{why}"
    );

    // A peer that sends something that isn't a URL entry, or is cut off in the middle of one.
    for bad in ["{\"url\":\"nonsense\"}\n", "{\"url\":\"http://a.te"] {
        let (mut all, addrs) = meshes(2).await;
        let mut s = TcpStream::connect(addrs[0]).await.unwrap();
        s.write_all(format!("{TOKEN} 1\n{bad}").as_bytes())
            .await
            .unwrap();
        drop(s);
        let Event::Lost(why) = next(&mut all[0]).await else {
            panic!("accepted {bad}");
        };
        assert!(
            why.starts_with("lost the connection to worker 1: "),
            "{why}"
        );
    }
}
