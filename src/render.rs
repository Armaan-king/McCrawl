//! JavaScript sites: which downloaded pages are empty until a script runs (`is_shell`), which are a
//! site's bot check instead of the page (`is_check`), and a pool of headless Chromium tabs that runs a
//! shell's scripts and gives back the finished page (`Renderer`). The checks are only cheap text
//! searches, so every page can be looked at in the parse pool.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::fetch::{
    self, EventRequestPaused, FailRequestParams, RequestPattern, RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
use chromiumoxide::cdp::browser_protocol::target::CloseTargetParams;
use chromiumoxide::detection::{DetectionOptions, default_executable};
use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::{Browser, Page};
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use url::Url;

/// Fewer words of visible text than this, and a page may be a shell or a check.
pub const FEW_WORDS: usize = 50;
/// A page whose scripts do everything has almost no text: fewer words than this.
const NO_WORDS: usize = 10;
/// Ids of the empty element a JavaScript framework fills in: React, Vue, Next.js, Nuxt, Svelte,
/// Gatsby, Quasar and the like.
const APP_ROOTS: [&str; 8] = [
    "root",
    "app",
    "__next",
    "__nuxt",
    "svelte",
    "main-app",
    "___gatsby",
    "q-app",
];
/// What only a bot check page says: Cloudflare, DataDome, PerimeterX, Imperva, Sucuri, DDoS-Guard,
/// AWS WAF and the plain wordings. Not `/cdn-cgi/challenge-platform/`: Cloudflare adds that script to
/// ordinary pages too.
const CHECK_SIGNS: [&str; 13] = [
    "cf-chl-",
    "/orchestrate/chl_page/",
    "captcha-delivery.com",
    "px-captcha",
    "_incapsula_resource",
    "sucuri website firewall",
    "ddos-guard",
    "awswafintegration",
    "verify you are human",
    "verifying you are human",
    "checking your browser",
    "are you a robot",
    "unusual traffic from your computer",
];
/// Titles of check pages.
const CHECK_TITLES: [&str; 5] = [
    "just a moment",
    "client challenge", // Fastly's, on PyPI and MetaCPAN
    "attention required! | cloudflare",
    "access denied",
    "security check",
];

// -----------------------------------------------------------------------------

/// The page is empty until its JavaScript runs: little visible `text`, and the `html` shows why: an
/// empty element for a framework to fill in, or almost no text at all and a `<noscript>` about
/// JavaScript, a script that sends the browser on, or nothing but scripts. A meta refresh is not one:
/// it needs no browser. Nor is a bot check (`is_check`, asked first): a browser would get past it.
pub fn is_shell(text: &str, html: &[u8]) -> bool {
    let words = text.split_whitespace().count();
    if words >= FEW_WORDS {
        return false;
    }
    let html = html.to_ascii_lowercase();
    if meta_refresh(&html) {
        return false;
    }
    let none = words < NO_WORDS;
    // Javadoc and others say "JavaScript is disabled" on every page, short or not.
    empty_root(&html)
        || none && noscript_about_javascript(&html)
        || none && script_redirect(&html)
        || none && count(&html, b"<script") >= 3
}

// -----------------------------------------------------------------------------

/// The page is a bot check, not the page asked for: little visible `text` and a check page's title or
/// signs. Whatever the status: checks come with 200, 403, 429 and 503.
pub fn is_check(title: &str, text: &str, html: &[u8]) -> bool {
    if text.split_whitespace().count() >= FEW_WORDS {
        return false;
    }
    let title = title.trim().to_lowercase();
    let html = html.to_ascii_lowercase();
    CHECK_TITLES.iter().any(|t| title.starts_with(t))
        || CHECK_SIGNS
            .iter()
            .any(|s| find(&html, s.as_bytes(), 0).is_some())
}

// -----------------------------------------------------------------------------

/// `<div id="root"></div>` and the like, with any other attributes and only whitespace inside.
fn empty_root(html: &[u8]) -> bool {
    let mut at = 0;
    while let Some(start) = find(html, b"<div", at) {
        let Some(end) = find(html, b">", start) else {
            return false;
        };
        at = end + 1;
        let tag = &html[start + 4..end];
        let empty = html[at..].trim_ascii_start().starts_with(b"</div");
        if empty && id(tag).is_some_and(|id| APP_ROOTS.iter().any(|r| r.as_bytes() == id)) {
            return true;
        }
    }
    false
}

// -----------------------------------------------------------------------------

/// The value of a tag's `id` attribute, quoted or not.
fn id(tag: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    loop {
        let i = find(tag, b"id=", at)?;
        at = i + 3;
        // `id=`, not `data-id=` or `grid=`.
        if i > 0 && !tag[i - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = &tag[at..];
        return Some(match rest.first() {
            Some(&q @ (b'"' | b'\'')) => {
                let rest = &rest[1..];
                &rest[..rest.iter().position(|&b| b == q).unwrap_or(rest.len())]
            }
            _ => {
                let end = rest.iter().position(u8::is_ascii_whitespace);
                &rest[..end.unwrap_or(rest.len())]
            }
        });
    }
}

// -----------------------------------------------------------------------------

/// A `<noscript>` that mentions JavaScript ("You need to enable JavaScript to run this app").
fn noscript_about_javascript(html: &[u8]) -> bool {
    let mut at = 0;
    while let Some(start) = find(html, b"<noscript", at) {
        let end = find(html, b"</noscript", start).unwrap_or(html.len());
        if find(&html[..end], b"javascript", start).is_some() {
            return true;
        }
        at = end;
    }
    false
}

// -----------------------------------------------------------------------------

/// A script that sends the browser to another address.
fn script_redirect(html: &[u8]) -> bool {
    [
        "location.href",
        "location.replace(",
        "location.assign(",
        "window.location=",
        "window.location =",
    ]
    .iter()
    .any(|s| find(html, s.as_bytes(), 0).is_some())
}

// -----------------------------------------------------------------------------

/// `<meta http-equiv="refresh" ...>`, quoted or not.
fn meta_refresh(html: &[u8]) -> bool {
    [
        "http-equiv=\"refresh\"",
        "http-equiv='refresh'",
        "http-equiv=refresh",
    ]
    .iter()
    .any(|s| find(html, s.as_bytes(), 0).is_some())
}

// -----------------------------------------------------------------------------

fn count(html: &[u8], what: &[u8]) -> usize {
    let (mut n, mut at) = (0, 0);
    while let Some(i) = find(html, what, at) {
        n += 1;
        at = i + what.len();
    }
    n
}

// -----------------------------------------------------------------------------

/// Where `what` starts in `html`, looking from `from` on.
fn find(html: &[u8], what: &[u8], from: usize) -> Option<usize> {
    html.get(from..)?
        .windows(what.len())
        .position(|w| w == what)
        .map(|i| i + from)
}

// -----------------------------------------------------------------------------

/// How long a render may take: the page loads and its scripts run until it stops changing, or this
/// much time passes, and then it is taken as it is.
pub const LIMIT: Duration = Duration::from_secs(15);
/// The page counts as finished when it hasn't changed for this long.
const QUIET: Duration = Duration::from_secs(1);
/// How often to look whether it changed.
const POLL: Duration = Duration::from_millis(100);
/// Opening or closing a tab, reading the page, asking the browser whether it still answers.
const STEP: Duration = Duration::from_secs(5);
/// Chromium starting up.
const LAUNCH: Duration = Duration::from_secs(20);
/// Chromium's cache, per browser (it lives in the temp folder, often memory).
const CACHE_BYTES: u32 = 64 << 20;

/// Chromium's switches: chromiumoxide's defaults (0.9.1) less `disable-popup-blocking` (pop-ups
/// would be tabs nobody closes), and with no automatic https:// upgrade (open the address the crawler
/// downloaded).
const SWITCHES: [&str; 28] = [
    "disable-background-networking",
    "disable-background-timer-throttling",
    "disable-backgrounding-occluded-windows",
    "disable-breakpad",
    "disable-client-side-phishing-detection",
    "disable-component-extensions-with-background-pages",
    "disable-default-apps",
    "disable-dev-shm-usage",
    "disable-hang-monitor",
    "disable-ipc-flooding-protection",
    "disable-prompt-on-repost",
    "disable-renderer-backgrounding",
    "disable-sync",
    "force-color-profile=srgb",
    "metrics-recording-only",
    "no-first-run",
    // Tells the page it is automated (navigator.webdriver): we never hide that.
    "enable-automation",
    "password-store=basic",
    "use-mock-keychain",
    "enable-blink-features=IdleDetection",
    "lang=en_US",
    "enable-features=NetworkService,NetworkServiceInProcess",
    "disable-features=TranslateUI,HttpsUpgrades,HttpsFirstBalancedModeAutoEnable",
    "headless",
    "hide-scrollbars",
    "mute-audio",
    "disable-extensions",
    // Chromium picks a free port and says which.
    "remote-debugging-port=0",
];

/// A finished page: its address (a script may have moved on to another) and its HTML.
#[derive(Debug)]
pub struct Rendered {
    pub url: Url,
    pub html: String,
    /// The HTTP status the browser got for the page it ended at, if it says.
    pub status: Option<u16>,
}

/// Headless Chromium with up to `tabs` pages open at once. A tab that hangs is closed after `limit`;
/// a browser that crashes or stops answering is replaced at the next render.
pub struct Renderer {
    tabs: Semaphore,
    user_agent: String,
    limit: Duration,
    live: Mutex<Option<Arc<Live>>>,
}

/// A running browser.
struct Live {
    browser: Browser,
    /// Reads what the browser says; nothing happens in it without this.
    events: JoinHandle<()>,
    /// Held for what dropping it does.
    _chromium: Chromium,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.events.abort();
    }
}

/// The Chromium process, in a process group of its own with its helpers, and its profile folder.
struct Chromium {
    child: Child,
    pid: u32,
    /// Its own, so two browsers never share one.
    dir: PathBuf,
}

impl Drop for Chromium {
    fn drop(&mut self) {
        // The browser and every helper at once, so none writes to the folder afterwards.
        unsafe { libc::kill(-(self.pid as i32), libc::SIGKILL) };
        for _ in 0..100 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Renderer {
    /// Starts Chromium now, so a missing or broken one is known before any page needs it. Sends
    /// `user_agent` like the crawler's downloads.
    pub async fn start(tabs: usize, user_agent: &str, limit: Duration) -> Result<Self, String> {
        let renderer = Renderer {
            tabs: Semaphore::new(tabs.max(1)),
            user_agent: user_agent.to_owned(),
            limit,
            live: Mutex::new(None),
        };
        renderer.browser().await?;
        Ok(renderer)
    }

    /// Opens `url` in a new tab without images, fonts or video, waits until the page stops changing
    /// (or `limit` passes) and gives back what it shows then. Waits for a free tab first.
    pub async fn render(&self, url: &Url) -> Result<Rendered, String> {
        let _tab = self.tabs.acquire().await.expect("never closed");
        let live = self.browser().await?;
        let result = visit(&live.browser, url, self.limit).await;
        if result.is_err() && !matches!(timeout(STEP, live.browser.version()).await, Ok(Ok(_))) {
            // The browser itself is gone or stuck: the next render starts a new one.
            let mut current = self.live.lock().await;
            if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &live)) {
                *current = None;
            }
            return result
                .map_err(|e| format!("render: {e}; the browser stopped answering, restarting it"));
        }
        result.map_err(|e| format!("render: {e}"))
    }

    /// The running browser, started if there is none.
    async fn browser(&self) -> Result<Arc<Live>, String> {
        let mut live = self.live.lock().await;
        if live.is_none() {
            *live = Some(Arc::new(launch(&self.user_agent).await?));
        }
        Ok(Arc::clone(live.as_ref().expect("just set")))
    }
}

// -----------------------------------------------------------------------------

async fn launch(user_agent: &str) -> Result<Live, String> {
    static LAUNCHES: AtomicU64 = AtomicU64::new(0);
    let n = LAUNCHES.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mccrawl-chromium-{}-{n}", std::process::id()));
    let program = default_executable(DetectionOptions::default()).map_err(|e| {
        format!(
            "{e}: rendering needs Chromium; install it (for example `sudo pacman -S chromium`) \
             or set CHROME to its path"
        )
    })?;
    let mut command = Command::new(program);
    command
        .args(SWITCHES.map(|s| format!("--{s}")))
        .arg(format!("--user-agent={user_agent}"))
        .arg(format!("--disk-cache-size={CACHE_BYTES}"))
        .arg(format!("--user-data-dir={}", dir.display()))
        // Its crash reports in its own folder, not in the user's Chromium's.
        .env("BREAKPAD_DUMP_LOCATION", dir.join("crash"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    let parent = std::process::id();
    // Linux kills it the moment the thread that started it ends, so a McCrawl killed any way at all
    // (even SIGKILL, or out of memory) takes it along. That thread is one of the runtime's, which live
    // as long as McCrawl; were it another, a render would fail and the browser be replaced.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // McCrawl went before that took hold.
            if libc::getppid() as u32 != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("Chromium didn't start: {e}"))?;
    let pid = child.id().expect("not waited for");
    let stderr = child.stderr.take().expect("piped");
    // From here on, an error drops it: the process stops and the folder goes.
    let chromium = Chromium { child, pid, dir };
    // It says where it listens ("DevTools listening on ws://...") on its error output.
    let mut lines = BufReader::new(stderr).lines();
    let mut said = Vec::new();
    let found = timeout(LAUNCH, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some((_, ws)) = line.rsplit_once("listening on ")
                && ws.starts_with("ws")
            {
                return Some(ws.trim().to_owned());
            }
            said.push(line);
        }
        None
    })
    .await;
    let ws = match found {
        Ok(Some(ws)) => ws,
        _ if !said.is_empty() => {
            let last = said.split_off(said.len().saturating_sub(3)).join(" / ");
            return Err(format!("Chromium didn't start: {last}"));
        }
        Ok(None) => return Err("Chromium didn't start: it ended without a word".into()),
        Err(_) => {
            let secs = LAUNCH.as_secs();
            return Err(format!(
                "Chromium didn't start: not a word from it in {secs} s"
            ));
        }
    };
    // The rest of what it says is read and dropped, so it never waits on a full pipe.
    let mut rest = lines.into_inner();
    tokio::spawn(async move { tokio::io::copy(&mut rest, &mut tokio::io::sink()).await });
    let config = HandlerConfig {
        // Bad certificates are refused, as the crawler's downloads refuse them.
        ignore_https_errors: false,
        viewport: Some(Viewport::default()),
        ..HandlerConfig::default()
    };
    let (browser, mut handler) = Browser::connect_with_config(ws, config)
        .await
        .map_err(|e| format!("couldn't reach Chromium: {e}"))?;
    // An error means the connection to the browser is gone; render notices and replaces it.
    let events = tokio::spawn(async move { while let Some(Ok(())) = handler.next().await {} });
    Ok(Live {
        browser,
        events,
        _chromium: chromium,
    })
}

// -----------------------------------------------------------------------------

/// One render in its own tab, closed afterwards whatever happened.
async fn visit(browser: &Browser, url: &Url, limit: Duration) -> Result<Rendered, String> {
    let page = match timeout(STEP, browser.new_page("about:blank")).await {
        Ok(Ok(page)) => page,
        Ok(Err(e)) => return Err(format!("couldn't open a tab: {e}")),
        Err(_) => return Err("couldn't open a tab: timed out".into()),
    };
    let result = load(&page, url, limit).await;
    // Unlike Page.close, this runs none of the page's scripts, so it also closes a page stuck in one.
    let _ = timeout(
        STEP,
        browser.execute(CloseTargetParams::new(page.target_id().clone())),
    )
    .await;
    result
}

async fn load(page: &Page, url: &Url, limit: Duration) -> Result<Rendered, String> {
    let deadline = Instant::now() + limit;
    let mut paused = page
        .event_listener::<EventRequestPaused>()
        .await
        .map_err(|e| e.to_string())?;
    let mut heavy: Vec<_> = [ResourceType::Image, ResourceType::Font, ResourceType::Media]
        .into_iter()
        .map(|kind| RequestPattern {
            url_pattern: None,
            resource_type: Some(kind),
            request_stage: Some(RequestStage::Request),
        })
        .collect();
    // Chromium asks every site for its icon too.
    heavy.push(RequestPattern {
        url_pattern: Some("*/favicon.ico".into()),
        resource_type: None,
        request_stage: Some(RequestStage::Request),
    });
    let blocking = fetch::EnableParams {
        patterns: Some(heavy),
        handle_auth_requests: None,
    };
    timeout(STEP, page.execute(blocking))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    // The browser holds every image, font and video request until told what to do: refuse them.
    let refuse = async {
        while let Some(request) = paused.next().await {
            let refused =
                FailRequestParams::new(request.request_id.clone(), ErrorReason::BlockedByClient);
            let _ = page.execute(refused).await;
        }
        std::future::pending::<()>().await;
    };
    let open = async {
        // Loaded, or still loading at the deadline (a slow script elsewhere): take what is there.
        if let Ok(Err(e)) = timeout_at(deadline, page.goto(url.as_str())).await {
            return Err(e.to_string());
        }
        settle(page, deadline).await;
        let html = timeout(STEP, page.content())
            .await
            .map_err(|_| "the page stopped answering".to_string())?
            .map_err(|e| e.to_string())?;
        let at = match timeout(STEP, page.url()).await {
            Ok(Ok(Some(at))) => Url::parse(&at).ok(),
            _ => None,
        };
        let asked = "performance.getEntriesByType('navigation')[0]?.responseStatus ?? 0";
        let status = match timeout(STEP, page.evaluate(asked)).await {
            Ok(Ok(status)) => status.into_value::<u16>().ok().filter(|&s| s != 0),
            _ => None,
        };
        Ok(Rendered {
            url: at.unwrap_or_else(|| url.clone()),
            html,
            status,
        })
    };
    tokio::select! {
        rendered = open => rendered,
        () = refuse => unreachable!("never ends"),
    }
}

/// Waits until the page has kept the same size for `QUIET`, or until the deadline.
async fn settle(page: &Page, deadline: Instant) {
    let (mut size, mut since) = (None, Instant::now());
    loop {
        sleep(POLL).await;
        let Ok(Ok(now)) = timeout_at(
            deadline,
            page.evaluate("document.documentElement.outerHTML.length"),
        )
        .await
        else {
            return;
        };
        let now = now.into_value::<u64>().ok();
        if now != size {
            (size, since) = (now, Instant::now());
        } else if since.elapsed() >= QUIET {
            return;
        }
    }
}
