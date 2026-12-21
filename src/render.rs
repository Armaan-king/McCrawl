//! JavaScript sites: which downloaded pages are empty until a script runs (`is_shell`), and which
//! are a site's bot check instead of the page (`is_check`). Only cheap text searches, so every page
//! can be looked at in the parse pool.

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
