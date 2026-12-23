use mccrawl::render::{FEW_WORDS, is_check, is_shell};

fn words(n: usize) -> String {
    vec!["word"; n].join(" ")
}

fn page(head: &str, body: &str) -> Vec<u8> {
    format!("<!doctype html><html><head>{head}</head><body>{body}</body></html>").into_bytes()
}

// ---------- shells ----------

#[test]
fn an_empty_element_for_a_framework_is_a_shell() {
    for body in [
        r#"<div id="root"></div>"#,
        "<div id='app'>\n  </div>",
        "<div id=__next></div>",
        r#"<div class="x" data-x="1" id="__nuxt" hidden></div>"#,
        r#"<DIV ID="ROOT"></DIV>"#,
        r#"<div id="___gatsby"></div><script src=a.js></script>"#,
    ] {
        assert!(is_shell("", &page("", body)), "{body}");
        // Still with some text around it, as long as there's little.
        assert!(is_shell(&words(FEW_WORDS - 1), &page("", body)), "{body}");
    }
}

#[test]
fn a_filled_or_unknown_element_is_not() {
    for body in [
        r#"<div id="root"><p>Hello</p></div>"#,
        r#"<div id="root"><!-- --></div>"#,
        r#"<div id="sidebar"></div>"#,
        r#"<div data-id="root"></div>"#,
        r#"<div grid="root"></div>"#,
        r#"<div id="rooted"></div>"#,
        r#"<section id="root"></section>"#,
        r#"<div id="root">"#,
    ] {
        assert!(!is_shell("", &page("", body)), "{body}");
    }
}

#[test]
fn a_page_with_enough_text_is_never_a_shell() {
    let body = r#"<div id="root"></div><noscript>Enable JavaScript</noscript>
                  <script></script><script></script><script></script>"#;
    assert!(!is_shell(&words(FEW_WORDS), &page("", body)));
}

#[test]
fn with_almost_no_text_a_javascript_notice_a_script_redirect_or_only_scripts_make_a_shell() {
    let script = "<script src=a.js></script>";
    let shells = [
        "<noscript>You need to enable JavaScript to run this app.</noscript>".to_owned(),
        "<noscript><p>Please turn on <b>JavaScript</b></p></noscript>".to_owned(),
        "<script>window.location.href = '/new'</script>".to_owned(),
        "<script>location.replace('/new')</script>".to_owned(),
        "<script>window.location='/new'</script>".to_owned(),
        script.repeat(3),
    ];
    for body in &shells {
        assert!(is_shell(&words(9), &page("", body)), "{body}");
        // Javadoc says "JavaScript is disabled" on every page: with some text, it's a page.
        assert!(!is_shell(&words(10), &page("", body)), "{body}");
    }
    for body in [
        "<noscript><img src=pixel.gif></noscript>".to_owned(),
        "<noscript><img src=pixel.gif></noscript><p>Built with JavaScript</p>".to_owned(),
        script.repeat(2),
        "<p>Read about location services.</p>".to_owned(),
    ] {
        assert!(!is_shell("", &page("", &body)), "{body}");
    }
}

#[test]
fn a_meta_refresh_needs_no_browser() {
    for head in [
        r#"<meta http-equiv="refresh" content="0; url=/new">"#,
        "<meta http-equiv='Refresh' content='0;url=/new'>",
        "<meta http-equiv=refresh content=0;url=/new>",
    ] {
        let html = page(
            head,
            r#"<div id="root"></div><script>location.href='/new'</script>"#,
        );
        assert!(!is_shell("", &html), "{head}");
    }
}

#[test]
fn odd_html_never_breaks_it() {
    for html in [
        &b""[..],
        b"<div",
        b"<div id=",
        b"<div id='root",
        b"<div id=\"root\"></div",
        b"<noscript>javascript",
        b"<noscript",
        b"\xff\xfe<div id=root></div>",
    ] {
        is_shell("", html);
        is_check("", "", html);
    }
    assert!(is_shell("", b"<div id=root></div"));
    assert!(is_shell("", b"\xff\xfe<div id=root></div>"));
}

// ---------- bot checks ----------

#[test]
fn a_check_page_is_known_by_its_title_or_its_signs() {
    for title in [
        "Just a moment...",
        "  JUST A MOMENT  ",
        "Client Challenge",
        "Attention Required! | Cloudflare",
        "Access Denied",
        "Security check",
    ] {
        assert!(is_check(title, "", b"<html></html>"), "{title}");
    }
    for sign in [
        "<script src=/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=1>",
        "<div id=cf-chl-widget-a1></div>",
        r#"<script src="https://ct.captcha-delivery.com/c.js"></script>"#,
        r#"<div id="px-captcha"></div>"#,
        r#"<script src="/_Incapsula_Resource?SWJIYLWA=1"></script>"#,
        "<title>Access denied</title><h1>Sucuri WebSite Firewall</h1>",
        "<p>Verify you are human by completing the action below.</p>",
        "<p>Our systems have detected unusual traffic from your computer network.</p>",
    ] {
        assert!(is_check("", "a few words", sign.as_bytes()), "{sign}");
    }
}

#[test]
fn an_ordinary_page_is_not_a_check() {
    // Cloudflare adds this script to ordinary pages too.
    let html = page(
        "<title>Docs</title>",
        r#"<script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script><p>Docs</p>"#,
    );
    assert!(!is_check("Docs", "Docs", &html));
    // A long page that talks about bot checks, or is titled like one.
    let article = page("", "<p>How CAPTCHA works: verify you are human</p>");
    assert!(!is_check(
        "Just a moment with Rust",
        &words(FEW_WORDS),
        &article
    ));
    assert!(!is_check("Access denied", &words(FEW_WORDS), &article));
    assert!(!is_check("Momentum", "", b""));
    // Short, and its title only mentions it.
    assert!(!is_check("Why you get Access Denied", "a few words", b""));
}

// ---------- the browser ----------
//
// These start headless Chromium: without it they fail and say how to install it.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, USER_AGENT};
use axum::response::{IntoResponse, Response};
use mccrawl::render::{LIMIT, Renderer};
use tokio::sync::{RwLock, RwLockReadGuard};
use url::Url;

const AGENT: &str = "McCrawl/0.1 (+https://example.com/contact)";

#[derive(Default)]
struct Seen {
    /// Every request: its path and User-Agent.
    log: Mutex<Vec<(String, String)>>,
    busy: AtomicUsize,
    most_busy: AtomicUsize,
}

/// A local site of pages that need a browser, and what it was asked for.
async fn site() -> (SocketAddr, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let app = Router::new().fallback(answer).with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (addr, seen)
}

async fn answer(State(seen): State<Arc<Seen>>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    let agent = req
        .headers()
        .get(USER_AGENT)
        .map_or("", |v| v.to_str().unwrap())
        .to_owned();
    seen.log.lock().unwrap().push((path.clone(), agent));
    let html = |body: &str| {
        (
            [(CONTENT_TYPE, "text/html")],
            format!("<!doctype html><html><head><title>t</title></head><body>{body}</body></html>"),
        )
            .into_response()
    };
    match path.as_str() {
        "/shell" => html(
            r#"<div id="root"></div><script>
            setTimeout(() => { document.getElementById("root").innerHTML =
              '<p>Written by a script after the download</p><a href="/next">next page</a>' }, 300)</script>"#,
        ),
        // The second half comes after the page has loaded, and well before the page is taken.
        "/late" => html(
            r#"<div id="root"></div><script>
            document.getElementById("root").innerHTML = "<p>first half</p>";
            addEventListener("load", () => setTimeout(() =>
              document.getElementById("root").innerHTML += "<p>second half</p>", 700))</script>"#,
        ),
        // A clock that never stops changing.
        "/clock" => html(
            r#"<p>The time</p><span id="t"></span><script>
            setInterval(() => document.getElementById("t").textContent += ".", 50)</script>"#,
        ),
        "/heavy" => html(
            r#"<link rel="stylesheet" href="/style.css"><p class="f">Some text</p>
            <img src="/pic.png"><video src="/clip.mp4" autoplay muted preload="auto"></video>
            <script src="/app.js"></script>"#,
        ),
        "/style.css" => (
            [(CONTENT_TYPE, "text/css")],
            "@font-face { font-family: F; src: url(/font.woff2) } .f { font-family: F }",
        )
            .into_response(),
        "/app.js" => (
            [(CONTENT_TYPE, "text/javascript")],
            r#"document.body.insertAdjacentHTML("beforeend", "<p>from app.js</p>")"#,
        )
            .into_response(),
        "/moved" => html(r#"<script>location.href = "/target"</script>"#),
        "/moved-later" => html(
            r#"<p>Moving on</p><script>
            addEventListener("load", () => setTimeout(() => location.href = "/target", 300))</script>"#,
        ),
        "/target" => html("<p>The page the script led to</p>"),
        "/size" => html(
            r#"<p id="size"></p><script>
            document.getElementById("size").textContent = innerWidth + " by " + innerHeight</script>"#,
        ),
        "/hang" => html("<p>Stuck</p><script>while (true) {}</script>"),
        "/talker" => html(
            r#"<p>Talks to the site</p><script>setInterval(() => fetch("/ping"), 50)</script>"#,
        ),
        "/opener" => html(r#"<p>Opens a pop-up</p><script>window.open("/popup")</script>"#),
        "/slow" => {
            let now = seen.busy.fetch_add(1, Ordering::SeqCst) + 1;
            seen.most_busy.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(400)).await;
            seen.busy.fetch_sub(1, Ordering::SeqCst);
            html("<p>Slow page</p>")
        }
        "/slow-down" => (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [(CONTENT_TYPE, "text/html")],
            "<p>Too many requests</p>",
        )
            .into_response(),
        _ => (axum::http::StatusCode::NOT_FOUND, "no such page").into_response(),
    }
}

/// The crash test kills every Chromium this test program started, so it runs alone.
static ALONE: RwLock<()> = RwLock::const_new(());

async fn shared() -> RwLockReadGuard<'static, ()> {
    ALONE.read().await
}

/// Kills this program's child processes: Chromium, the only ones it starts. How many.
fn kill_our_browsers() -> usize {
    let me = std::process::id().to_string();
    let mut killed = 0;
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // "pid (name) state parent ...": the name may hold spaces and brackets.
        let parent = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1));
        if parent == Some(me.as_str()) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            killed += 1;
        }
    }
    killed
}

async fn browser(tabs: usize, limit: Duration) -> Renderer {
    Renderer::start(tabs, AGENT, limit)
        .await
        .expect("these tests need Chromium (sudo pacman -S chromium)")
}

fn at(addr: SocketAddr, path: &str) -> Url {
    Url::parse(&format!("http://{addr}{path}")).unwrap()
}

fn paths(seen: &Seen) -> Vec<String> {
    seen.log
        .lock()
        .unwrap()
        .iter()
        .map(|(p, _)| p.clone())
        .collect()
}

#[tokio::test]
async fn a_shell_comes_back_with_the_text_and_links_its_script_writes() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let url = at(addr, "/shell");
    let download = reqwest::get(url.clone())
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let before = mccrawl::parse::parse(&url, &download);
    assert!(is_shell(&before.text, &download), "the download is a shell");
    let page = browser(1, LIMIT).await.render(&url).await.unwrap();
    assert_eq!(page.url, url);
    let after = mccrawl::parse::parse(&page.url, page.html.as_bytes());
    assert!(
        after
            .text
            .contains("Written by a script after the download"),
        "{}",
        after.text
    );
    assert_eq!(
        after
            .links
            .iter()
            .map(|l| l.url.as_str())
            .collect::<Vec<_>>(),
        [at(addr, "/next").as_str()]
    );
    assert!(!is_shell(&after.text, page.html.as_bytes()));
}

#[tokio::test]
async fn it_waits_until_the_page_stops_changing() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let page = browser(1, LIMIT)
        .await
        .render(&at(addr, "/late"))
        .await
        .unwrap();
    assert!(
        page.html.contains("first half") && page.html.contains("second half"),
        "{}",
        page.html
    );
}

#[tokio::test]
async fn a_page_that_never_stops_changing_is_taken_at_the_limit() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let limit = Duration::from_secs(3);
    let renderer = browser(1, limit).await;
    let started = Instant::now();
    let page = renderer.render(&at(addr, "/clock")).await.unwrap();
    let took = started.elapsed();
    assert!(page.html.contains("The time"), "{}", page.html);
    assert!(
        took >= limit - Duration::from_millis(500) && took < limit + Duration::from_secs(2),
        "{took:?}"
    );
}

#[tokio::test]
async fn images_fonts_and_video_are_never_asked_for_and_every_request_says_who_we_are() {
    let _shared = shared().await;
    let (addr, seen) = site().await;
    let renderer = browser(1, LIMIT).await;
    let started = Instant::now();
    let page = renderer.render(&at(addr, "/heavy")).await.unwrap();
    // Refused at once, not held: the page loads, and isn't taken only at the limit.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(page.html.contains("from app.js"), "{}", page.html);
    let mut asked = paths(&seen);
    asked.sort();
    assert_eq!(asked, ["/app.js", "/heavy", "/style.css"]);
    for (path, agent) in seen.log.lock().unwrap().iter() {
        assert_eq!(agent, AGENT, "{path}");
    }
}

#[tokio::test]
async fn a_script_that_moves_on_gives_the_page_it_leads_to() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let renderer = browser(1, LIMIT).await;
    // At once, and after the page has loaded.
    for path in ["/moved", "/moved-later"] {
        let page = renderer.render(&at(addr, path)).await.unwrap();
        assert_eq!(page.url, at(addr, "/target"), "{path}");
        assert!(
            page.html.contains("The page the script led to"),
            "{path}: {}",
            page.html
        );
    }
}

#[tokio::test]
async fn the_status_the_browser_got_comes_back() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let renderer = browser(1, LIMIT).await;
    for (path, status) in [("/shell", 200), ("/slow-down", 429), ("/nowhere", 404)] {
        let page = renderer.render(&at(addr, path)).await.unwrap();
        assert_eq!(page.status, Some(status), "{path}");
    }
}

#[tokio::test]
async fn a_page_stuck_in_a_script_ends_with_an_error_and_the_next_one_works() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let limit = Duration::from_secs(2);
    let renderer = browser(1, limit).await;
    let started = Instant::now();
    let err = renderer.render(&at(addr, "/hang")).await.unwrap_err();
    assert!(
        started.elapsed() < limit + Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert!(err.starts_with("render: "), "{err}");
    assert!(
        !err.contains("restarting"),
        "the browser itself still answers: {err}"
    );
    let page = renderer.render(&at(addr, "/shell")).await.unwrap();
    assert!(page.html.contains("Written by a script"), "{}", page.html);
}

#[tokio::test]
async fn a_site_that_cant_be_reached_is_an_error() {
    let _shared = shared().await;
    let renderer = browser(1, LIMIT).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let err = renderer.render(&at(closed, "/")).await.unwrap_err();
    assert!(err.contains("ERR_CONNECTION_REFUSED"), "{err}");
    let (addr, _) = site().await;
    assert!(renderer.render(&at(addr, "/target")).await.is_ok());
}

#[tokio::test]
async fn a_browser_that_crashes_is_replaced_and_none_leaves_anything_behind() {
    let _alone = ALONE.write().await;
    let (addr, _) = site().await;
    let renderer = browser(1, LIMIT).await;
    assert_eq!(our_folders(), 1);
    assert_eq!(kill_our_browsers(), 1);
    let err = renderer.render(&at(addr, "/shell")).await.unwrap_err();
    assert!(err.contains("restarting"), "{err}");
    let page = renderer.render(&at(addr, "/shell")).await.unwrap();
    assert!(page.html.contains("Written by a script"), "{}", page.html);
    // The crashed browser's folder is gone already, the new one's once the renderer is.
    assert_eq!(our_folders(), 1);
    drop(renderer);
    assert_eq!(our_folders(), 0);
    assert_eq!(kill_our_browsers(), 0);
    // Its helpers went with it, at once.
    let ours = format!("mccrawl-chromium-{}-", std::process::id());
    assert_eq!(processes_with(&ours), Vec::<i32>::new());
}

/// Chromium profile folders this program made and left.
fn our_folders() -> usize {
    let ours = format!("mccrawl-chromium-{}-", std::process::id());
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&ours))
        .count()
}

#[tokio::test]
async fn no_more_tabs_than_asked_are_open_at_once() {
    let _shared = shared().await;
    let (addr, seen) = site().await;
    let renderer = Arc::new(browser(2, LIMIT).await);
    let renders: Vec<_> = (0..5)
        .map(|i| {
            // Not five times one address: Chromium's cache would make them wait for each other.
            let (renderer, url) = (Arc::clone(&renderer), at(addr, &format!("/slow?{i}")));
            tokio::spawn(async move { renderer.render(&url).await })
        })
        .collect();
    for render in renders {
        assert!(render.await.unwrap().unwrap().html.contains("Slow page"));
    }
    assert_eq!(seen.most_busy.load(Ordering::SeqCst), 2);
    assert_eq!(paths(&seen).len(), 5);
}

#[tokio::test]
async fn a_finished_tab_is_closed() {
    let _shared = shared().await;
    let (addr, seen) = site().await;
    let renderer = browser(1, LIMIT).await;
    renderer.render(&at(addr, "/talker")).await.unwrap();
    let pings = || paths(&seen).iter().filter(|p| *p == "/ping").count();
    // A ping sent just before the tab closed may still be on its way.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after = pings();
    assert!(after > 5, "it talked while open: {after}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(pings(), after, "and is silent once closed");
}

#[tokio::test]
async fn a_pop_up_never_opens() {
    let _shared = shared().await;
    let (addr, seen) = site().await;
    let page = browser(1, LIMIT)
        .await
        .render(&at(addr, "/opener"))
        .await
        .unwrap();
    assert!(page.html.contains("Opens a pop-up"));
    assert_eq!(paths(&seen), ["/opener"]);
}

/// Run in a child process by `chromium_dies_with_the_program_that_started_it`.
#[tokio::test]
#[ignore = "run by chromium_dies_with_the_program_that_started_it"]
async fn hold_a_browser() {
    if std::env::var_os("MCCRAWL_HOLD_BROWSER").is_none() {
        return;
    }
    let _renderer = browser(1, LIMIT).await;
    println!("browser ready");
    tokio::time::sleep(Duration::from_secs(60)).await;
}

/// Processes whose command line holds `needle`.
fn processes_with(needle: &str) -> Vec<i32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains(needle))
        })
        .collect()
}

#[tokio::test]
async fn chromium_dies_with_the_program_that_started_it() {
    use std::io::BufRead;
    // Not while the crash test kills this program's children: this one's would be among them.
    let _shared = shared().await;
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["hold_a_browser", "--exact", "--ignored", "--nocapture"])
        .env("MCCRAWL_HOLD_BROWSER", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let folder = std::env::temp_dir().join(format!("mccrawl-chromium-{}-0", holder.id()));
    let lines = std::io::BufReader::new(holder.stdout.take().unwrap()).lines();
    assert!(
        lines.map_while(Result::ok).any(|l| l == "browser ready"),
        "the browser never started"
    );
    let theirs = format!("--user-data-dir={}", folder.display());
    assert!(
        processes_with(&theirs).len() >= 3,
        "Chromium and its helpers run"
    );
    // Its crash reports would go to its own folder, not the user's Chromium's.
    let reports = format!("--database={}", folder.join("crash").display());
    assert!(
        !processes_with(&reports).is_empty(),
        "crash reports elsewhere"
    );
    // Killed so hard it can clean up nothing.
    holder.kill().unwrap();
    holder.wait().unwrap();
    let killed = Instant::now();
    while !processes_with(&theirs).is_empty() {
        assert!(
            killed.elapsed() < Duration::from_secs(5),
            "{:?} outlived it",
            processes_with(&theirs)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Its folder is left: nothing ran to remove it.
    assert!(folder.exists());
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test]
async fn pages_are_shown_at_800_by_600() {
    let _shared = shared().await;
    let (addr, _) = site().await;
    let page = browser(1, LIMIT)
        .await
        .render(&at(addr, "/size"))
        .await
        .unwrap();
    assert!(page.html.contains("800 by 600"), "{}", page.html);
}
