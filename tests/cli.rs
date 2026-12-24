//! The `mccrawl` binary end to end: bad arguments refused before anything is created, a crawl
//! of a local site, a stop signal (graceful, then forced), the mock web server and a bench; and
//! judge, compare, index and search, with a fake Python that logs what it was asked to run.
//! Output is piped here, so these runs also check the plain mode: no color, no redraws.
//! Linux only: the tests send signals and read `/proc`.
#![cfg(target_os = "linux")]

mod common;

use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mccrawl");
const CONTACT: &str = "https://example.com/bot";

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mccrawl-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn command(args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args)
        .env_remove("NO_COLOR")
        .env_remove("MCCRAWL_CONTACT")
        .env_remove("MCCRAWL_PYTHON");
    c
}

fn mccrawl(args: &[&str]) -> Output {
    command(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A started binary that is killed when dropped, so a failing test can't leave it running:
/// it holds the test's output open, and cargo would wait for it forever.
struct Running(Child);

impl std::ops::Deref for Running {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(cmd: &mut Command) -> Running {
    Running(cmd.spawn().unwrap())
}

fn signal(child: &Child, sig: i32) {
    // SAFETY: kill only sends a signal to the child we started.
    assert_eq!(unsafe { libc::kill(child.id() as i32, sig) }, 0);
}

/// Waits up to `limit` for the child to exit.
fn wait(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Runs to the end, or is killed after `limit` (then None): a broken build that keeps serving
/// fails the test instead of hanging it.
fn run_for(args: &[&str], limit: Duration) -> Option<(ExitStatus, String)> {
    let mut child = start(command(args).stdout(Stdio::null()).stderr(Stdio::piped()));
    let status = wait(&mut child, limit)?; // on a timeout, dropping `child` kills it
    Some((status, read_all(child.stderr.take())))
}

fn read_all(r: Option<impl Read>) -> String {
    let mut out = String::new();
    r.unwrap().read_to_string(&mut out).unwrap();
    out
}

/// A local site, served from its own thread for the rest of the test. It records each
/// request's User-Agent.
///
/// - `/` links to `/a` and `/b`, which are leaves;
/// - `/endless/{n}` takes 50 ms and links to `/endless/{n+1}`;
/// - `/hang` never answers.
fn site() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let agents = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&agents);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let app = Router::new().fallback(move |headers: HeaderMap, uri: Uri| {
                let log = Arc::clone(&log);
                async move { respond(&log, &headers, uri.path()).await }
            });
            axum::serve(listener, app).await.unwrap();
        });
    });
    (addr, agents)
}

async fn respond(log: &Mutex<Vec<String>>, headers: &HeaderMap, path: &str) -> Response {
    let agent = headers
        .get("user-agent")
        .map(|v| v.to_str().unwrap().to_owned());
    log.lock().unwrap().push(agent.unwrap_or_default());
    if path == "/robots.txt" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path == "/hang" {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
    if let Some(n) = path.strip_prefix("/endless/") {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let next = n.parse::<u64>().unwrap() + 1;
        return Html(format!(r#"<a href="/endless/{next}">next</a>"#)).into_response();
    }
    match path {
        "/" => Html(r#"<a href="/a">a</a> <a href="/b">b</a>"#).into_response(),
        // Empty until its script runs.
        "/app" => Html(
            r#"<div id="root"></div><script>
            document.getElementById('root').innerHTML = '<p>Written by the script</p>'</script>"#,
        )
        .into_response(),
        _ => Html("leaf").into_response(),
    }
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn help_lists_every_command_and_flag() {
    let o = mccrawl(&["--help"]);
    assert!(o.status.success());
    let help = text(&o.stdout);
    for word in [
        "crawl",
        "judge",
        "compare",
        "index",
        "search",
        "mockweb",
        "bench",
        "--theme",
        "monokai",
        "mocha",
        "Examples:",
        "mccrawl search \"how does Raft elect a leader\"",
    ] {
        assert!(help.contains(word), "{word} missing from:\n{help}");
    }
    let help = text(&mccrawl(&["search", "--help"]).stdout);
    for flag in [
        "<QUESTION>",
        "-n <N>",
        "--by",
        "meaning",
        "keywords",
        "--fast",
        "--index",
    ] {
        assert!(help.contains(flag), "{flag} missing from:\n{help}");
    }
    let help = text(&mccrawl(&["index", "--help"]).stdout);
    assert!(
        help.contains("<CRAWL>...") && help.contains("--out"),
        "{help}"
    );
    assert!(!help.contains('\x1b'), "color in piped help");
    let help = text(&mccrawl(&["crawl", "--help"]).stdout);
    for flag in [
        "--seeds",
        "--contact",
        "--out",
        "--budget",
        "--concurrency",
        "--per-host-cap",
        "--min-delay-ms",
        "--max-rate",
        "--workers",
        "--save-every-ms",
        "--resume",
        "--guesser",
        "--breadth-first",
        "--explore",
        "--render",
        "--render-tabs",
    ] {
        assert!(help.contains(flag), "{flag} missing");
    }
    assert!(help.contains("MCCRAWL_CONTACT"), "{help}");
    // 128 slots is the home-network limit; more took a home router down.
    assert!(help.contains("[default: 128]"), "{help}");
    let o = mccrawl(&["--version"]);
    assert_eq!(
        text(&o.stdout).trim(),
        format!("mccrawl {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn crawl_refuses_bad_input_before_creating_anything() {
    let d = dir("refuse");
    let seeds = d.join("seeds.txt");
    std::fs::write(&seeds, "http://127.0.0.1:9/\n").unwrap();
    let out = d.join("out");
    let crawl = |extra: &[&str]| {
        let mut args = vec![
            "crawl",
            "--seeds",
            s(&seeds),
            "--out",
            s(&out),
            "--breadth-first",
        ];
        args.extend(extra);
        mccrawl(&args)
    };
    // Usage errors: clap's exit code 2.
    let usage: [&[&str]; 27] = [
        &[],
        &["--contact", CONTACT, "--budget", "0"],
        &["--contact", CONTACT, "--budget", "-1"],
        &["--contact", CONTACT, "--budget", "lots"],
        &["--contact", CONTACT, "--concurrency", "0"],
        &["--contact", CONTACT, "--per-host-cap", "0"],
        &["--contact", CONTACT, "--min-delay-ms", "86400001"],
        &["--contact", CONTACT, "--max-rate", "0"],
        &["--contact", CONTACT, "--max-rate", "-5"],
        &["--contact", CONTACT, "--max-rate", "1000001"],
        &["--contact", CONTACT, "--max-rate", "NaN"],
        &["--contact", CONTACT, "--max-rate", "fast"],
        &["--contact", CONTACT, "--workers", "0"],
        &["--contact", CONTACT, "--workers", "257"],
        &["--contact", CONTACT, "--save-every-ms", "0"],
        &["--contact", CONTACT, "--save-every-ms", "86400001"],
        &["--contact", CONTACT, "--explore", "1.01"],
        &["--contact", CONTACT, "--explore=-0.1"],
        &["--contact", CONTACT, "--explore", "NaN"],
        &["--contact", CONTACT, "--explore", "10%"],
        &["--resume", "somewhere"], // it has seeds and an output directory of its own
        &["--contact", CONTACT, "--theme", "neon"],
        &["--contact", CONTACT, "--bogus"],
        &["--contact", CONTACT, "--guesser", "somewhere"], // and --breadth-first
        &["--contact", CONTACT, "--render-tabs", "2"],     // without --render
        &["--contact", CONTACT, "--render", "--render-tabs", "0"],
        &["--contact", CONTACT, "--render", "--render-tabs", "65"],
    ];
    for extra in usage {
        let o = crawl(extra);
        assert_eq!(o.status.code(), Some(2), "{extra:?}: {}", text(&o.stderr));
        assert!(!out.exists(), "{extra:?} created the output");
    }
    assert!(text(&crawl(&[]).stderr).contains("--contact is needed"));
    // MCCRAWL_CONTACT gives it once for every crawl; an empty one is no contact.
    let with_env = |value: &str, extra: &[&str]| {
        let mut args = vec![
            "crawl",
            "--seeds",
            s(&seeds),
            "--out",
            s(&out),
            "--breadth-first",
        ];
        args.extend(extra);
        command(&args)
            .env("MCCRAWL_CONTACT", value)
            .output()
            .unwrap()
    };
    let o = with_env("", &[]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o.stderr));
    assert!(!out.exists());
    // It is checked like --contact, and --contact wins over it.
    let o = with_env("not a contact", &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("error: --contact: the contact must be"));
    let flag_wins = ["--contact", CONTACT, "--workers", "9", "--concurrency", "8"];
    let o = with_env("not a contact", &flag_wins);
    let err = text(&o.stderr);
    assert!(
        err.contains("error: 9 workers need at least 9 slots"),
        "{err}"
    );
    assert!(!out.exists());
    // A resumed crawl keeps its own contact: the variable doesn't clash with --resume.
    let o = command(&["crawl", "--resume", s(&d)])
        .env("MCCRAWL_CONTACT", CONTACT)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(text(&o.stderr).contains("there is no saved crawl in"));
    for setting in [
        &["--budget", "5"][..],
        &["--workers", "2"],
        &["--contact", CONTACT],
        &["--guesser", "somewhere"],
        &["--breadth-first"],
        &["--explore", "0.1"],
        &["--render"],
        &["--render", "--render-tabs", "2"],
    ] {
        let o = mccrawl(&[&["crawl", "--resume", s(&d)], setting].concat());
        assert_eq!(o.status.code(), Some(2), "{setting:?}");
    }
    let o = mccrawl(&["crawl", "--resume", s(&d), "--theme", "mocha"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("error: there is no saved crawl in"));
    // Errors found by the crawler: exit code 1, one plain `error:` line.
    let o = crawl(&["--contact", "not a contact"]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        err.contains("error: --contact: the contact must be"),
        "{err}"
    );
    let missing = mccrawl(&[
        "crawl",
        "--seeds",
        s(&d.join("nope.txt")),
        "--contact",
        CONTACT,
    ]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stderr).contains("error: can't read the seeds file"));
    let o = crawl(&["--contact", CONTACT, "--workers", "9", "--concurrency", "8"]);
    assert_eq!(o.status.code(), Some(1));
    let err = text(&o.stderr);
    assert!(
        err.contains("error: 9 workers need at least 9 slots"),
        "{err}"
    );
    assert!(!out.exists());
    std::fs::write(&seeds, "# nothing usable\nftp://x.com/\nexample.com\n").unwrap();
    let o = crawl(&["--contact", CONTACT]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        err.contains("line 2: skipped") && err.contains("line 3: skipped"),
        "{err}"
    );
    assert!(err.contains("error: no usable seed URLs in"), "{err}");
    assert!(!out.exists());
    assert!(!err.contains('\x1b'));
    // An earlier crawl's output: refused, and left as it was.
    std::fs::write(&seeds, "http://127.0.0.1:9/\n").unwrap();
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("pages.jsonl"), "keep").unwrap();
    let o = crawl(&["--contact", CONTACT]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("already holds crawl output; pick another --out"));
    assert_eq!(std::fs::read(out.join("pages.jsonl")).unwrap(), b"keep");
    std::fs::remove_dir_all(&d).ok();
}

/// A Python stand-in: logs `cwd|args` to `$FAKE_LOG`, writes what score.py and judge.py would,
/// prints a line for harvest.py and the results in `$FAKE_HITS` for a search, sleeps
/// `$FAKE_SLEEP` seconds, and exits with `$FAKE_EXIT`.
const FAKE_PYTHON: &str = r#"#!/bin/sh
echo "$(pwd)|$*" >> "$FAKE_LOG"
case "$1" in
  */score.py) for last; do :; done; : > "$last" ;;
  */judge.py) : > "$4" ;;
  */harvest.py) echo "the harvest table" ;;
  */search.py) [ "$2" = query ] && cat "$FAKE_HITS" ;;
esac
sleep "${FAKE_SLEEP:-0}"
exit "${FAKE_EXIT:-0}"
"#;

struct Fake {
    root: PathBuf,
    log: PathBuf,
    hits: PathBuf,
    python: PathBuf,
}

impl Fake {
    fn new(name: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = dir(name);
        let python = root.join("python");
        std::fs::write(&python, FAKE_PYTHON).unwrap();
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (log, hits) = (root.join("log"), root.join("hits.jsonl"));
        std::fs::write(&hits, "").unwrap();
        Fake {
            root,
            log,
            hits,
            python,
        }
    }

    /// A crawl folder with only a `report.json`, which is all a finished crawl needs here.
    fn crawl(&self, name: &str) -> PathBuf {
        let d = self.root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("report.json"), "{}").unwrap();
        d
    }

    /// `mccrawl` with this Python, run from the fake's folder, with its folder as `$HOME`.
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = command(args);
        c.current_dir(&self.root)
            .env("HOME", &self.root)
            .env("MCCRAWL_PYTHON", &self.python)
            .env("FAKE_LOG", &self.log)
            .env("FAKE_HITS", &self.hits);
        c.envs(env.iter().copied()).output().unwrap()
    }

    /// The runs logged since the last call, as `script args` with the paths shortened.
    fn runs(&self) -> Vec<String> {
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        let _ = std::fs::remove_file(&self.log);
        let project = env!("CARGO_MANIFEST_DIR");
        log.lines()
            .map(|l| {
                let (cwd, args) = l.split_once('|').unwrap();
                assert_eq!(cwd, project, "not run from the project folder: {l}");
                args.replace(&format!("{project}/"), "")
                    .replace(s(&self.root), "ROOT")
            })
            .collect()
    }
}

/// Sets a file's modification time `secs` from now.
fn touch(path: &Path, secs: i64) {
    let now = std::time::SystemTime::now();
    let at = if secs >= 0 {
        now + Duration::from_secs(secs as u64)
    } else {
        now - Duration::from_secs(secs.unsigned_abs())
    };
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

#[test]
fn judge_compare_and_index_run_the_python_half_with_the_paths_filled_in() {
    let f = Fake::new("python");
    let (a, b) = (f.crawl("a"), f.crawl("b"));
    // judge: score.py then judge.py, with absolute paths (it was given a relative one), from
    // the project folder, where the scripts find data/.
    let o = f.run(&["judge", "a"], &[]);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    assert_eq!(
        f.runs(),
        [
            "ml/score.py ROOT/a --out ROOT/a/scored.jsonl",
            "ml/judge.py score ROOT/a/scored.jsonl ROOT/a/judged.jsonl",
        ]
    );
    let banner = format!("McCrawl {} · judge · 1 crawl · ", env!("CARGO_PKG_VERSION"));
    assert!(stderr.contains(&banner), "{stderr}");
    assert!(stderr.contains("▸ reading the pages of ") && stderr.contains("▸ judging them"));
    assert!(
        stdout.is_empty() && !stderr.contains('\x1b'),
        "{stdout}{stderr}"
    );
    // judge always judges again; several crawls in turn.
    assert!(f.run(&["judge", s(&a), s(&b)], &[]).status.success());
    assert_eq!(f.runs().len(), 4);
    // compare judges only the crawls that need it: here none, then the one ended since.
    let o = f.run(&["compare", s(&a), s(&b)], &[]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(f.runs(), ["ml/harvest.py ROOT/a ROOT/b"]);
    assert!(text(&o.stdout).contains("the harvest table"));
    assert!(text(&o.stderr).contains("· compare · 2 crawls · good = the judge's p ≥ 0.5 · "));
    touch(&b.join("judged.jsonl"), -60); // judged a minute before the crawl was carried on
    assert!(f.run(&["compare", s(&a), s(&b)], &[]).status.success());
    assert_eq!(
        f.runs(),
        [
            "ml/score.py ROOT/b --out ROOT/b/scored.jsonl",
            "ml/judge.py score ROOT/b/scored.jsonl ROOT/b/judged.jsonl",
            "ml/harvest.py ROOT/a ROOT/b",
        ]
    );
    // Missing either file means judging again.
    std::fs::remove_file(a.join("scored.jsonl")).unwrap();
    let c = f.crawl("c");
    std::fs::write(c.join("scored.jsonl"), "").unwrap();
    touch(&c.join("scored.jsonl"), -60);
    assert!(f.run(&["index", s(&a), s(&b), s(&c)], &[]).status.success());
    let runs = f.runs();
    assert_eq!(runs.len(), 5, "{runs:?}");
    assert!(
        runs[0].starts_with("ml/score.py ROOT/a ") && runs[2].starts_with("ml/score.py ROOT/c ")
    );
    // index: into ~/mccrawl-data/search, or --out made absolute, then the search to try next.
    assert_eq!(
        runs[4],
        "ml/search.py index ROOT/a ROOT/b ROOT/c --out ROOT/mccrawl-data/search"
    );
    let o = f.run(&["index", s(&a), "--out", "idx"], &[]);
    assert!(o.status.success());
    assert_eq!(f.runs(), ["ml/search.py index ROOT/a --out ROOT/idx"]);
    assert!(text(&o.stderr).contains("· index · 1 crawl · into "));
    assert!(text(&o.stdout).contains("next  mccrawl search \"your question\" --index "));
    let o = f.run(&["index", s(&a)], &[]);
    assert_eq!(
        text(&o.stdout).trim(),
        "next  mccrawl search \"your question\""
    );
    f.runs();
    // A folder without a crawl is refused before any Python runs; so is a missing one.
    std::fs::create_dir_all(f.root.join("empty")).unwrap();
    for args in [
        ["judge", "empty"],
        ["compare", "nowhere"],
        ["index", "empty"],
    ] {
        let o = f.run(&args, &[]);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(text(&o.stderr).contains("holds no crawl: there is no report.json in it"));
        assert!(f.runs().is_empty(), "{args:?} ran Python");
    }
    // Usage errors: no crawl given.
    for cmd in ["judge", "compare", "index"] {
        assert_eq!(f.run(&[cmd], &[]).status.code(), Some(2), "{cmd}");
    }
    std::fs::remove_dir_all(&f.root).ok();
}

#[test]
fn a_failed_or_stopped_script_ends_the_job_there() {
    let f = Fake::new("python-fails");
    f.crawl("a");
    let o = f.run(&["judge", "a"], &[("FAKE_EXIT", "3")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("error: ml/score.py stopped with an error (above)"));
    assert_eq!(f.runs().len(), 1, "judge.py ran after score.py failed");
    // A Python that can't be started is named.
    let o = f.run(&["judge", "a"], &[("MCCRAWL_PYTHON", "/nowhere/python")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        text(&o.stderr).contains("error: can't run /nowhere/python"),
        "{}",
        text(&o.stderr)
    );
    // Ctrl-C (here to mccrawl alone, so the script runs on to its end) stops after the script.
    let mut c = command(&["judge", "a"]);
    c.current_dir(&f.root)
        .env("MCCRAWL_PYTHON", &f.python)
        .env("FAKE_LOG", &f.log)
        .env("FAKE_SLEEP", "1")
        .stderr(Stdio::piped());
    let mut child = start(&mut c);
    std::thread::sleep(Duration::from_millis(400));
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(5)).expect("still running");
    assert_eq!(status.code(), Some(1));
    let stderr = read_all(child.stderr.take());
    assert!(
        stderr.contains("error: stopped during ml/score.py"),
        "{stderr}"
    );
    assert_eq!(f.runs().len(), 1, "judge.py ran after a stop");
    std::fs::remove_dir_all(&f.root).ok();
}

#[test]
fn search_asks_search_py_and_shows_its_results() {
    let f = Fake::new("search");
    std::fs::write(
        &f.hits,
        concat!(
            r#"{"title": "How Raft elects a leader", "url": "https://raft.dev/", "match": 0.97, "quality": 0.9, "sentence": "A candidate needs a majority."}"#,
            "\n",
            r#"{"title": "", "url": "https://x.dev/", "match": null, "quality": 0.25, "sentence": ""}"#,
            "\n"
        ),
    )
    .unwrap();
    let o = f.run(&["search", "how does Raft elect a leader"], &[]);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    assert_eq!(
        f.runs(),
        [
            "ml/search.py query how does Raft elect a leader --index ROOT/mccrawl-data/search -n 10 --by both --json"
        ]
    );
    let want = "   1  How Raft elects a leader\n      match 0.97 · quality 0.90\n      https://raft.dev/\n      \
                A candidate needs a majority.\n\n   2  https://x.dev/\n      quality 0.25\n      https://x.dev/\n\n";
    assert_eq!(stdout, want);
    let banner = format!(
        "McCrawl {} · search · by meaning and keywords · reranked · in ",
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        stderr.contains(&banner) && !stderr.contains("searching"),
        "{stderr}"
    );
    // Every option reaches search.py; --fast skips the reranker.
    let o = f.run(
        &[
            "search",
            "EADDRINUSE",
            "-n",
            "3",
            "--by",
            "keywords",
            "--fast",
            "--index",
            "idx",
        ],
        &[],
    );
    assert!(o.status.success());
    assert_eq!(
        f.runs(),
        ["ml/search.py query EADDRINUSE --index ROOT/idx -n 3 --by keywords --no-rerank --json"]
    );
    assert!(text(&o.stderr).contains("· search · by keywords · fast · in "));
    assert!(
        f.run(&["search", "q", "--by", "meaning"], &[])
            .status
            .success()
    );
    assert!(f.runs()[0].contains(" --by meaning --json"));
    // No results; results it can't read; a failed search.
    std::fs::write(&f.hits, "").unwrap();
    assert_eq!(
        text(&f.run(&["search", "q"], &[]).stdout),
        "  nothing found\n"
    );
    std::fs::write(&f.hits, "not json\n").unwrap();
    let o = f.run(&["search", "q"], &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("error: ml/search.py gave a result McCrawl can't read"));
    let o = f.run(&["search", "q"], &[("FAKE_EXIT", "1")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("error: ml/search.py stopped with an error (above)"));
    f.runs();
    // Usage errors, before any Python runs.
    for args in [
        &["search"][..],
        &["search", ""],
        &["search", "q", "-n", "0"],
        &["search", "q", "--by", "colour"],
    ] {
        assert_eq!(f.run(args, &[]).status.code(), Some(2), "{args:?}");
    }
    assert!(f.runs().is_empty());
    std::fs::remove_dir_all(&f.root).ok();
}

#[test]
fn crawl_fetches_a_site_and_prints_a_summary() {
    let (addr, agents) = site();
    let d = dir("crawl");
    let seeds = d.join("seeds.txt");
    std::fs::write(
        &seeds,
        format!("# a test site\nhttp://{addr}/\nnot a url\n"),
    )
    .unwrap();
    let out = d.join("out");
    let args = [
        "crawl",
        "--seeds",
        s(&seeds),
        "--contact",
        CONTACT,
        "--out",
        s(&out),
        "--min-delay-ms",
        "0",
        "--budget",
        "100",
        "--concurrency",
        "7",
        "--per-host-cap",
        "9",
        "--max-rate",
        "1000",
        "--breadth-first",
    ];
    let o = mccrawl(&args);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    assert!(
        stderr.contains("warning: ") && stderr.contains("line 3: skipped"),
        "{stderr}"
    );
    let banner = format!(
        "McCrawl {} · crawl · 1 seed · budget 100 · 7 slots · breadth-first · out ",
        env!("CARGO_PKG_VERSION")
    );
    assert!(stderr.contains(&banner), "{stderr}");
    for want in [
        "✓ done",
        "3 pages",
        &format!("out     {}", out.display()),
        "pages.jsonl · report.json · 1 WARC file",
        &format!("next    mccrawl index {}", out.display()),
    ] {
        assert!(stdout.contains(want), "{want:?} missing from:\n{stdout}");
    }
    assert!(
        !stdout.contains('\x1b') && !stderr.contains('\x1b'),
        "color in piped output"
    );
    // Every request (robots.txt and 3 pages) carried the contact.
    let agents = agents.lock().unwrap().clone();
    assert_eq!(agents, vec![format!("McCrawl/0.1 (+{CONTACT})"); 4]);
    let report = json(&out.join("report.json"));
    assert_eq!(
        (
            report["pages"].as_u64(),
            report["config"]["budget"].as_u64()
        ),
        (Some(3), Some(100))
    );
    assert_eq!(
        report["config"]["user_agent"],
        format!("McCrawl/0.1 (+{CONTACT})")
    );
    let config = &report["config"];
    assert_eq!(
        (&config["concurrency"], &config["per_host_cap"]),
        (&Value::from(7), &Value::from(9))
    );
    assert_eq!(config["min_delay_secs"], 0.0);
    assert_eq!(config["max_rate"], 1000.0);
    assert_eq!(config["guesser"], Value::Null);
    let rows = std::fs::read_to_string(out.join("pages.jsonl")).unwrap();
    assert_eq!(rows.lines().count(), 3);

    // Split between 2 workers: the same pages (one site, so one of them does it all).
    let split = d.join("split");
    let mut args2 = args.to_vec();
    args2[6] = s(&split);
    args2.extend(["--workers", "2"]);
    let o = mccrawl(&args2);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    assert!(
        stderr.contains(" · 7 slots · 2 workers · breadth-first · out "),
        "{stderr}"
    );
    for want in [
        "✓ done",
        "3 pages",
        "worker-0 to worker-1 · report.json · 2 WARC files",
    ] {
        assert!(stdout.contains(want), "{want:?} missing from:\n{stdout}");
    }
    let report = json(&split.join("report.json"));
    assert_eq!(
        (&report["pages"], &report["config"]["workers"]),
        (&3.into(), &2.into())
    );

    // Without --out: a new run directory under $HOME/mccrawl-data, shown with `~`.
    let home = d.join("home");
    let o = command(&[&args[..5], &["--breadth-first"]].concat())
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("out     ~/mccrawl-data/run-"),
        "{}",
        text(&o.stdout)
    );
    let runs: Vec<_> = std::fs::read_dir(home.join("mccrawl-data"))
        .unwrap()
        .collect();
    assert_eq!(runs.len(), 1);
    assert!(
        runs[0]
            .as_ref()
            .unwrap()
            .path()
            .join("report.json")
            .exists()
    );
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn crawl_orders_by_the_link_guesser_unless_told_otherwise() {
    let (addr, _) = site();
    let d = dir("guesser");
    let seeds = d.join("seeds.txt");
    std::fs::write(&seeds, format!("http://{addr}/\n")).unwrap();
    let home = d.join("home");
    let crawl = |out: &str, extra: &[&str]| {
        let out = d.join(out);
        let mut args = vec![
            "crawl",
            "--seeds",
            s(&seeds),
            "--contact",
            CONTACT,
            "--out",
            s(&out),
            "--min-delay-ms",
            "0",
        ];
        args.extend(extra);
        (command(&args).env("HOME", &home).output().unwrap(), out)
    };
    // None made yet: how to make one, or how to do without.
    let (o, out) = crawl("none", &[]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    let how = "error: no link guesser in ~/mccrawl-data/guesser: make it with \
               `HF_HUB_OFFLINE=1 .venv/bin/python ml/guesser.py export`, or crawl with --breadth-first";
    assert!(err.contains(how), "{err}");
    assert!(!out.exists());
    let nowhere = d.join("nowhere");
    let (o, out) = crawl("elsewhere", &["--guesser", s(&nowhere)]);
    assert_eq!(o.status.code(), Some(1));
    let want = format!("error: no link guesser in {}:", nowhere.display());
    assert!(text(&o.stderr).contains(&want), "{}", text(&o.stderr));
    assert!(!out.exists());
    // A broken one is refused before anything starts, by one process or by several.
    let broken = d.join("broken");
    common::word_model(&broken, &[]);
    std::fs::write(broken.join("model.bin"), "MCGUESS1").unwrap();
    for workers in ["1", "2"] {
        let args = ["--guesser", s(&broken), "--workers", workers];
        let (o, out) = crawl(&format!("broken-{workers}"), &args);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(
            err.contains("error: link guesser: ") && err.contains("model.bin is cut short"),
            "{err}"
        );
        assert!(!out.exists(), "{err}");
    }
    // The one in ~/mccrawl-data/guesser, used by one process and by two.
    let model = home.join("mccrawl-data").join("guesser");
    common::word_model(&model, &[("a:b", 3.0)]);
    for (workers, fact) in [
        ("1", " · 128 slots · guesser · out "),
        ("2", " · 2 workers · guesser · out "),
    ] {
        let (o, out) = crawl(&format!("run-{workers}"), &["--workers", workers]);
        let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
        assert!(o.status.success(), "{stderr}");
        assert!(stderr.contains(fact), "{stderr}");
        assert!(stdout.contains("3 pages"), "{stdout}");
        let report = json(&out.join("report.json"));
        assert_eq!(report["config"]["guesser"], s(&model), "{report}");
        assert_eq!(report["config"]["explore"], 0.0, "{report}");
    }
    let (o, out) = crawl("explore", &["--explore", "0.07"]);
    let stderr = text(&o.stderr);
    assert!(
        stderr.contains(" · guesser · 7% random links · out "),
        "{stderr}"
    );
    let report = json(&out.join("report.json"));
    assert_eq!(report["config"]["explore"], 0.07, "{report}");
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn crawl_renders_pages_that_need_javascript_only_with_render() {
    let (addr, _) = site();
    let d = dir("render");
    let seeds = d.join("seeds.txt");
    std::fs::write(&seeds, format!("http://{addr}/app\n")).unwrap();
    let crawl = |out: &str, chrome: Option<&str>, extra: &[&str]| {
        let out = d.join(out);
        let mut args = vec![
            "crawl",
            "--seeds",
            s(&seeds),
            "--contact",
            CONTACT,
            "--out",
            s(&out),
            "--min-delay-ms",
            "0",
            "--breadth-first",
        ];
        args.extend(extra);
        let mut cmd = command(&args);
        if let Some(chrome) = chrome {
            cmd.env("CHROME", chrome);
        }
        (cmd.output().unwrap(), out)
    };
    let text_of = |out: &Path| {
        let rows = std::fs::read_to_string(out.join("pages.jsonl")).unwrap();
        let row: Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
        row["text"].as_str().unwrap().to_owned()
    };
    for (name, extra, tabs) in [
        ("tabs", &["--render", "--render-tabs", "3"][..], 3),
        ("on", &["--render"], 4),
    ] {
        let (o, out) = crawl(name, None, extra);
        let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
        assert!(o.status.success(), "{stderr}");
        assert!(
            stderr.contains(" · breadth-first · rendering · out "),
            "{stderr}"
        );
        assert!(stdout.contains("  1 rendered · 0 bot checks"), "{stdout}");
        let report = json(&out.join("report.json"));
        assert_eq!(
            (&report["config"]["render"], &report["rendered"]),
            (&Value::from(tabs), &Value::from(1))
        );
        assert_eq!(text_of(&out), "Written by the script");
    }
    let (o, out) = crawl("off", None, &[]);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    assert!(
        !stderr.contains("rendering") && !stdout.contains("rendered"),
        "{stderr}{stdout}"
    );
    assert_eq!(json(&out.join("report.json"))["config"]["render"], 0);
    assert_eq!(text_of(&out), "");
    // A browser that can't start stops the crawl before anything is written, in one process or two.
    for workers in ["1", "2"] {
        let args = ["--render", "--workers", workers];
        let (o, out) = crawl(&format!("broken-{workers}"), Some("/bin/false"), &args);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(
            err.contains("error: ") && err.contains("Chromium didn't start"),
            "{err}"
        );
        assert!(!out.exists(), "{err}");
    }
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn a_stop_signal_ends_the_crawl_gracefully_and_a_second_quits_at_once() {
    let (addr, _) = site();
    let d = dir("stop");
    let seeds = d.join("seeds.txt");
    let crawl = |path: &str, out: &Path| {
        std::fs::write(&seeds, format!("http://{addr}{path}\n")).unwrap();
        let args = [
            "crawl",
            "--seeds",
            s(&seeds),
            "--contact",
            CONTACT,
            "--out",
            s(out),
            "--min-delay-ms",
            "0",
            "--breadth-first",
        ];
        start(command(&args).stdout(Stdio::piped()).stderr(Stdio::piped()))
    };

    // An endless site: past 5 s a plain progress line is logged; Ctrl-C then stops the crawl
    // within moments, with every output written.
    let out = d.join("graceful");
    let mut child = crawl("/endless/0", &out);
    std::thread::sleep(Duration::from_millis(5600));
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(5)).expect("still running after Ctrl-C");
    let (stdout, stderr) = (read_all(child.stdout.take()), read_all(child.stderr.take()));
    assert!(status.success(), "{status:?}: {stderr}");
    assert!(stdout.contains("✓ stopped early"), "{stdout}");
    assert!(!stdout.contains("next "), "{stdout}");
    // One plain progress line at 5 s (the next would come at 10 s).
    assert_eq!(stderr.matches("s  pages ").count(), 1, "{stderr}");
    assert!(stderr.contains("/100000 ("), "{stderr}");
    let report = json(&out.join("report.json"));
    // 50 ms answers, then k = 5 × 50 ms between them: about 3 pages a second.
    assert!(report["pages"].as_u64().unwrap() >= 10, "{report}");

    // The command it ends with carries it on, with the pages and the time it had.
    let resume = format!("resume  mccrawl crawl --resume {}", s(&out));
    assert!(stdout.contains(&resume), "{stdout}");
    let mut child = start(
        command(&["crawl", "--resume", s(&out)])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    std::thread::sleep(Duration::from_millis(1500));
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(5)).expect("still running after Ctrl-C");
    let stderr = read_all(child.stderr.take());
    assert!(status.success(), "{status:?}: {stderr}");
    assert!(
        stderr.contains("carrying on · budget 100,000 · 128 slots · breadth-first"),
        "{stderr}"
    );
    let longer = json(&out.join("report.json"));
    let more = |key: &str| longer[key].as_f64().unwrap() - report[key].as_f64().unwrap();
    assert!(more("pages") >= 1.0 && more("wall_secs") >= 1.0, "{longer}");
    assert!(more("cpu_secs") >= 0.0, "{longer}");
    // Starting anew in there is refused, but there is a way on.
    let mut child = crawl("/endless/0", &out);
    let stderr = read_all(child.stderr.take());
    assert!(stderr.contains("pick another --out"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "carry on with: mccrawl crawl --resume {}",
            s(&out)
        )),
        "{stderr}"
    );

    // A fetch that never ends: SIGTERM starts the 10 s grace period, and a second signal
    // quits at once with 130.
    let out = d.join("forced");
    let mut child = crawl("/hang", &out);
    std::thread::sleep(Duration::from_millis(800));
    signal(&child, libc::SIGTERM);
    assert!(
        wait(&mut child, Duration::from_millis(1000)).is_none(),
        "didn't wait for the fetch"
    );
    let t = Instant::now();
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(2)).expect("a second signal didn't quit");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(status.code(), Some(130));
    let stderr = read_all(child.stderr.take());
    assert!(stderr.contains("forced stop: the output may be incomplete"));
    assert!(
        stderr.contains("\x1b[?7h\x1b[?25h"),
        "the terminal isn't restored"
    );
    assert!(!out.join("report.json").exists());
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn mockweb_serves_until_ctrl_c() {
    use std::os::unix::process::CommandExt;
    let mut cmd = command(&[
        "mockweb",
        "--port",
        "0",
        "--hosts",
        "20",
        "--latency-ms",
        "0",
    ]);
    // Cargo raises its own open-file limit and children inherit it, so start the binary at a
    // low one, the way a login shell usually does.
    // SAFETY: getrlimit and setrlimit are async-signal-safe and only touch the rlimit given.
    unsafe {
        cmd.pre_exec(|| {
            let mut lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim);
            lim.rlim_cur = lim.rlim_max.min(256);
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
            Ok(())
        });
    }
    let mut child = start(cmd.stdout(Stdio::piped()));
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let try_line = lines
        .by_ref()
        .map(Result::unwrap)
        .find(|l| l.contains("curl --resolve"))
        .expect("no curl example");
    let port: u16 = try_line
        .rsplit("http://h4.mock:")
        .next()
        .and_then(|rest| rest.strip_suffix("/p/1"))
        .unwrap()
        .parse()
        .unwrap();
    // h1 is the Crawl-delay host.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        tcp,
        "GET /robots.txt HTTP/1.1\r\nHost: h1.mock:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    tcp.read_to_string(&mut reply).unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.contains("Crawl-delay: 2"),
        "{reply}"
    );
    // The open-file limit was raised to the hard limit.
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", child.id())).unwrap();
    let files: Vec<&str> = limits
        .lines()
        .find(|l| l.starts_with("Max open files"))
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(files[3], files[4], "soft limit not raised: {files:?}");
    assert_ne!(
        files[3], "256",
        "the hard limit is 256 too, so this proves nothing"
    );
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(3)).expect("still serving after Ctrl-C");
    assert!(status.success(), "{status:?}");

    // Bad settings are usage errors; a taken port is a plain error.
    for bad in [
        ["--latency-ms", "5..1"],
        ["--latency-ms", "x"],
        ["--latency-ms", "60001"],
        ["--hosts", "0"],
    ] {
        let args = ["mockweb", "--port", "0", bad[0], bad[1]];
        let (status, _) = run_for(&args, Duration::from_secs(5)).expect("accepted, and served");
        assert_eq!(status.code(), Some(2), "{bad:?}");
    }
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let (status, stderr) = run_for(&["mockweb", "--port", &port], Duration::from_secs(5))
        .expect("served on another port");
    assert_eq!(status.code(), Some(1));
    assert!(
        stderr.contains(&format!("error: can't listen on 127.0.0.1:{port}")),
        "{stderr}"
    );
}

#[test]
fn bench_runs_each_concurrency_and_writes_bench_json() {
    let d = dir("bench");
    let out = d.join("raw");
    let o = mccrawl(&[
        "bench",
        "--hosts",
        "20",
        "--pages",
        "40",
        "--mode",
        "raw",
        "--concurrency",
        "2,4,4",
        "--out",
        s(&out),
    ]);
    let (stdout, stderr) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{stderr}");
    let table: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        table[0],
        "| workers | slots | pages/s | p50 ms | p99 ms | CPU s | peak RSS MiB |"
    );
    assert_eq!(table.len(), 5, "{stdout}");
    for (line, slots) in table[2..].iter().zip(["2", "4", "4"]) {
        assert!(
            line.starts_with(&format!("|       1 | {slots:>5} |")),
            "{line}"
        );
    }
    assert_eq!(stderr.matches("✓ ").count(), 3, "{stderr}");
    let bench = json(&out.join("bench.json"));
    assert_eq!(
        (
            bench["mode"].as_str(),
            bench["ceiling_pages_per_sec"].is_null()
        ),
        (Some("raw"), true)
    );
    let settings =
        ["min_delay_secs", "delay_factor", "mock_latency_ms"].map(|k| bench[k].to_string());
    assert_eq!(settings, ["0.0", "0.0", "[0,0]"]);
    let runs = bench["runs"].as_array().unwrap();
    let slots: Vec<u64> = runs
        .iter()
        .map(|r| r["concurrency"].as_u64().unwrap())
        .collect();
    assert_eq!(slots, [2, 4, 4]);
    for (i, run) in runs.iter().enumerate() {
        let fetched = run["pages"].as_u64().unwrap() + run["errors"].as_u64().unwrap();
        assert_eq!(fetched, 40, "{run}");
        assert!(run["ceiling_pct"].is_null() && run["stopped_early"] == false);
        let c = slots[i];
        assert!(
            out.join(format!("{}-w1-c{c}", i + 1))
                .join("report.json")
                .exists()
        );
    }
    // Every number of workers with every concurrency.
    let split = d.join("workers");
    let o = mccrawl(&[
        "bench",
        "--hosts",
        "20",
        "--pages",
        "40",
        "--mode",
        "raw",
        "--concurrency",
        "4,8",
        "--workers",
        "1,2",
        "--out",
        s(&split),
    ]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let table = text(&o.stdout);
    let rows: Vec<&str> = table.lines().skip(2).map(|l| &l[..19]).collect();
    assert_eq!(
        rows,
        [
            "|       1 |     4 |",
            "|       1 |     8 |",
            "|       2 |     4 |",
            "|       2 |     8 |"
        ]
    );
    let runs = json(&split.join("bench.json"))["runs"].clone();
    for (i, run) in runs.as_array().unwrap().iter().enumerate() {
        let fetched = run["pages"].as_u64().unwrap() + run["errors"].as_u64().unwrap();
        assert_eq!(
            (fetched, run["workers"].as_u64()),
            (40, Some(i as u64 / 2 + 1))
        );
        assert!(run["cpu_secs"].as_f64().unwrap() >= 0.0);
    }
    assert!(split.join("3-w2-c4/worker-1/report.json").exists());
    // The same --out again is refused before anything runs.
    let again = mccrawl(&["bench", "--hosts", "20", "--pages", "40", "--out", s(&out)]);
    assert_eq!(again.status.code(), Some(1));
    assert!(text(&again.stderr).contains("already holds a bench"));

    // Polite mode compares against the politeness ceiling: 8 hosts at 1/s and 1 at 1/2 s
    // (the 10th has robots.txt down).
    let out = d.join("polite");
    let o = mccrawl(&[
        "bench",
        "--hosts",
        "10",
        "--pages",
        "12",
        "--concurrency",
        "8",
        "--out",
        s(&out),
    ]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).starts_with("| workers | slots | pages/s | % of ceiling |"));
    let bench = json(&out.join("bench.json"));
    assert_eq!(bench["ceiling_pages_per_sec"], 8.5);
    let settings =
        ["min_delay_secs", "delay_factor", "mock_latency_ms"].map(|k| bench[k].to_string());
    assert_eq!(settings, ["1.0", "5.0", "[20,200]"]);
    let pct = bench["runs"][0]["ceiling_pct"].as_f64().unwrap();
    assert!(pct > 0.0 && pct <= 100.0, "{pct}");

    // Ctrl-C during the first of three polite runs: it stops early, and the others don't run.
    let out = d.join("stopped");
    let args = [
        "bench",
        "--hosts",
        "10",
        "--pages",
        "1000",
        "--concurrency",
        "4,8,16",
        "--out",
        s(&out),
    ];
    let mut child = start(command(&args).stdout(Stdio::piped()).stderr(Stdio::piped()));
    std::thread::sleep(Duration::from_millis(1500));
    signal(&child, libc::SIGINT);
    let status = wait(&mut child, Duration::from_secs(5)).expect("still running after Ctrl-C");
    assert!(status.success(), "{}", read_all(child.stderr.take()));
    let table = read_all(child.stdout.take());
    assert_eq!(table.lines().count(), 3, "{table}");
    let runs = json(&out.join("bench.json"))["runs"].clone();
    assert_eq!(runs.as_array().unwrap().len(), 1, "{runs}");
    assert_eq!(
        (&runs[0]["concurrency"], &runs[0]["stopped_early"]),
        (&Value::from(4), &Value::from(true))
    );
    assert!(!out.join("2-w1-c8").exists());
    std::fs::remove_dir_all(&d).ok();
}
