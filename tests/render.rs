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
