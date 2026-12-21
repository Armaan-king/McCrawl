//! The link guesser: tokens, hashing, the priority, loading, a hand-computed score
//! on a tiny model, and (ignored by default, needs `ml/guesser.py export`) parity with Python.

mod common;

use common::write_tokenizer;
use mccrawl::guesser::{self, Guesser, LOWEST, MAGIC};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};
use url::Url;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mccrawl-guesser-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

// -----------------------------------------------------------------------------

#[test]
fn fnv1a_matches_the_published_values() {
    assert_eq!(guesser::fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(guesser::fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(guesser::fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
}

#[test]
fn words_are_ascii_runs_lowercased() {
    let w: Vec<String> = guesser::words("Why FSYNC-is_hard, 2024!").collect();
    assert_eq!(w, ["why", "fsync", "is", "hard", "2024"]);
    let w: Vec<String> = guesser::words("Über uns").collect();
    assert_eq!(w, ["ber", "uns"]);
    assert_eq!(
        guesser::words("\u{212a} 关于").count(),
        0,
        "the Kelvin sign is not k"
    );
    assert_eq!(guesser::words("").count(), 0);
}

#[test]
fn tokens_match_the_python_ones() {
    let t = guesser::tokens(
        &url("https://a.test/x"),
        &url("https://Blog.A.test/posts/2024/Why-FSYNC.html?tag=io&p=2"),
        "Why fsync is hard",
        false,
        6,
    );
    assert_eq!(
        t,
        set(&[
            "a:why", "a:fsync", "a:is", "a:hard", "h:blog", "h:a", "h:test", "p:posts", "p:2024",
            "p:why", "p:fsync", "p:html", "q:tag", "q:io", "q:p", "q:2", "x:html", "d:3",
            "s:other"
        ])
    );
}

#[test]
fn tokens_edge_cases() {
    let src = url("https://a.test/x");
    let has = |dst: &str, anchor: &str, nofollow: bool, want: &[&str]| {
        let t = guesser::tokens(&src, &url(dst), anchor, nofollow, 6);
        for w in want {
            assert!(t.contains(*w), "{dst} {anchor:?}: no {w} in {t:?}");
        }
        t
    };
    has("https://a.test/y", "go", false, &["s:same"]);
    let t = has("https://a.test/", "  ", false, &["a:"]);
    assert_eq!(
        t.iter().filter(|x| x.starts_with("a:")).count(),
        1,
        "an empty anchor gives `a:` alone"
    );
    has("https://a.test/", "关于我们", false, &["a:"]);
    has("https://a.test", "x", false, &["d:0", "x:"]);
    has("https://a.test/1/2/3/4/5/6/7/8", "x", false, &["d:6"]);
    has("https://a.test/docs/", "x", false, &["x:", "d:1"]);
    has("https://a.test/a.b/c.TAR.GZ", "x", false, &["x:gz"]);
    has("https://a.test/", "x", true, &["nofollow"]);
    assert!(!has("https://a.test/", "x", false, &[]).contains("nofollow"));
    has("http://[::1]:8080/p", "x", false, &["h:1", "s:other"]);
    assert_eq!(guesser::hostname(&url("http://[::1]:8080/p")), "::1");
    assert_eq!(guesser::hostname(&url("http://127.0.0.1/")), "127.0.0.1");
}

#[test]
fn url_text_is_the_urls_words() {
    let u = url("https://Blog.A.test/posts/Why-FSYNC.html?tag=io");
    assert_eq!(
        guesser::url_text(&u),
        "blog a test posts why fsync html tag io"
    );
    assert_eq!(guesser::url_text(&url("https://a.test")), "a test");
}

#[test]
fn priority_orders_links_below_the_seeds() {
    assert_eq!(guesser::priority(1.0), -1);
    assert_eq!(guesser::priority(0.0), -1_000_001);
    assert_eq!(guesser::priority(1.5), -1, "clamped");
    assert_eq!(guesser::priority(-0.5), -1_000_001, "clamped");
    assert_eq!(guesser::priority(f32::NAN), LOWEST);
    assert!(LOWEST < guesser::priority(0.0));
    let ps: Vec<i32> = [0.0, 0.1, 0.25, 0.5, 0.9, 0.99, 1.0]
        .map(guesser::priority)
        .into();
    assert!(ps.windows(2).all(|w| w[0] < w[1]), "{ps:?}");
    assert!(
        ps.iter().all(|&p| p < 0),
        "seeds have priority 0 and come first"
    );
}

// -----------------------------------------------------------------------------

/// A tiny model: 16 word slots, 2-number word vectors, 2 hidden units, 4 words in the vocabulary.
struct Tiny {
    buckets: u32,
    max_depth: u32,
    dim: u32,
    hidden: u32,
    b: f32,
    b2: f32,
    w: Vec<f32>,
    w1: Vec<f32>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    vectors: Vec<f32>,
}

const VOCAB: [&str; 4] = ["[UNK]", "good", "docs", "##s"];

impl Tiny {
    fn new() -> Self {
        let (dim, hidden, buckets) = (2, 2, 16);
        let inputs = 2 * dim;
        Self {
            buckets,
            max_depth: 6,
            dim,
            hidden,
            b: -0.5,
            b2: 0.25,
            w: (0..buckets + 2).map(|i| (i as f32 - 8.0) / 10.0).collect(),
            w1: (0..hidden * inputs)
                .map(|i| ((i * 7 % 11) as f32 - 5.0) / 7.0)
                .collect(),
            b1: vec![0.1, -0.2],
            w2: vec![0.9, -1.3],
            vectors: vec![0.3, -0.7, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5], // [UNK] has one too: it must be left out
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut v = MAGIC.to_vec();
        for n in [
            self.buckets,
            self.max_depth,
            self.dim,
            VOCAB.len() as u32,
            self.hidden,
        ] {
            v.extend(n.to_le_bytes());
        }
        for f in [self.b, self.b2] {
            v.extend(f.to_le_bytes());
        }
        for arr in [&self.w, &self.w1, &self.b1, &self.w2, &self.vectors] {
            for f in arr.iter() {
                v.extend(f.to_le_bytes());
            }
        }
        v
    }

    fn write(&self, d: &Path) {
        fs::write(d.join("model.bin"), self.bytes()).unwrap();
        write_tokenizer(d, &VOCAB);
    }
}

/// The tiny model's score worked out step by step, independently of `Guesser::score`.
fn by_hand(m: &Tiny, src: &Url, dst: &Url, anchor: &str) -> f64 {
    let mut s = f64::from(m.b);
    for t in guesser::tokens(src, dst, anchor, false, m.max_depth as usize) {
        s += f64::from(m.w[(guesser::fnv1a(t.as_bytes()) % u64::from(m.buckets)) as usize]);
    }
    // the vocabulary's pieces: "good" → [1], "docs" → [2], "goods" → good ##s → [1, 3]; others unknown
    let embed = |ids: &[usize]| -> Vec<f64> {
        if ids.is_empty() {
            return vec![0.0; 2];
        }
        let mut v = [0.0f64; 2];
        for &i in ids {
            v[0] += f64::from(m.vectors[2 * i]);
            v[1] += f64::from(m.vectors[2 * i + 1]);
        }
        let n = ids.len() as f64;
        let (x, y) = (v[0] / n, v[1] / n);
        let norm = (x * x + y * y).sqrt();
        vec![x / norm, y / norm]
    };
    let pieces = |text: &str| -> Vec<usize> {
        text.split_whitespace()
            .flat_map(|w| match w.to_lowercase().as_str() {
                "good" => vec![1],
                "docs" => vec![2],
                "goods" => vec![1, 3],
                _ => vec![],
            })
            .collect()
    };
    let mut x = embed(&pieces(anchor));
    x.extend(embed(&pieces(&guesser::url_text(dst))));
    let mut net = f64::from(m.b2);
    for j in 0..m.hidden as usize {
        let row = &m.w1[j * x.len()..(j + 1) * x.len()];
        let h = f64::from(m.b1[j])
            + row
                .iter()
                .zip(&x)
                .map(|(a, b)| f64::from(*a) * b)
                .sum::<f64>();
        net += f64::from(m.w2[j]) * h.max(0.0);
    }
    1.0 / (1.0 + (-(s + net)).exp())
}

#[test]
fn scores_a_tiny_model_as_worked_out_by_hand() {
    let m = Tiny::new();
    let d = dir("tiny");
    m.write(&d);
    let g = Guesser::load(&d).unwrap();
    let src = url("https://a.test/");
    let cases = [
        ("https://a.test/docs/intro", "Good docs"),
        ("https://a.test/docs/intro", "goods"),
        ("https://b.test/cart", "Buy now"),
        ("https://b.test/", ""),
        ("https://a.test/blog/x?y=1", "good good"),
    ];
    let mut seen = Vec::new();
    for (dst, anchor) in cases {
        let (got, want) = (
            g.score(&src, &url(dst), anchor, false),
            by_hand(&m, &src, &url(dst), anchor),
        );
        assert!(
            (f64::from(got) - want).abs() < 1e-6,
            "{dst} {anchor:?}: {got} vs {want}"
        );
        assert!((0.0..=1.0).contains(&got));
        seen.push(got);
    }
    seen.dedup();
    assert!(
        seen.len() > 3,
        "different links get different scores: {seen:?}"
    );
}

// -----------------------------------------------------------------------------

#[test]
fn load_refuses_anything_that_does_not_fit() {
    let m = Tiny::new();
    let good = m.bytes();
    let refused = |name: &str, bytes: &[u8], want: &str| {
        let d = dir(name);
        fs::write(d.join("model.bin"), bytes).unwrap();
        write_tokenizer(&d, &VOCAB);
        let e = Guesser::load(&d)
            .err()
            .unwrap_or_else(|| panic!("{name}: loaded"));
        assert!(e.to_string().contains(want), "{name}: {e}");
    };
    let mut bad = good.clone();
    bad[0] = b'X';
    refused("magic", &bad, "wrong start");
    for cut in [4, 8, 20, 40, good.len() / 2, good.len() - 1] {
        refused(
            &format!("cut{cut}"),
            &good[..cut],
            if cut < 8 { "wrong start" } else { "cut short" },
        );
    }
    let mut long = good.clone();
    long.push(0);
    refused("long", &long, "1 bytes too many");
    let mut lying = good.clone();
    lying[8..12].copy_from_slice(&u32::MAX.to_le_bytes()); // 4 billion word slots
    refused("lying", &lying, "cut short");
    let mut zero = good.clone();
    zero[16..20].copy_from_slice(&0u32.to_le_bytes()); // dim 0
    refused("zero", &zero, "empty size");
    let mut vocab = good.clone();
    vocab[20..24].copy_from_slice(&5u32.to_le_bytes());
    refused("vocab", &vocab, "5 word vectors but tokenizer.json 4 words");
    let mut hidden = good.clone();
    hidden[24..28].copy_from_slice(&0u32.to_le_bytes());
    refused("hidden", &hidden, "empty size");

    let d = dir("no-tokenizer");
    fs::write(d.join("model.bin"), &good).unwrap();
    assert!(
        Guesser::load(&d)
            .err()
            .unwrap()
            .to_string()
            .contains("tokenizer.json")
    );
    let d = dir("no-model");
    write_tokenizer(&d, &VOCAB);
    assert_eq!(
        Guesser::load(&d).err().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

// -----------------------------------------------------------------------------

/// Python's scores of real links (`ml/guesser.py export` writes them) against Rust's.
/// Run with: cargo test --release --test guesser -- --ignored
#[test]
#[ignore]
fn matches_python_on_exported_links() {
    let d = std::env::var_os("MCCRAWL_GUESSER")
        .map_or_else(|| guesser::default_dir().unwrap(), PathBuf::from);
    let g = Guesser::load(&d).unwrap_or_else(|e| panic!("{e}: run `ml/guesser.py export` first"));
    let text = fs::read_to_string(d.join("parity.jsonl")).unwrap();
    let (mut n, mut worst) = (0, 0f64);
    for line in text.lines() {
        let r: serde_json::Value = serde_json::from_str(line).unwrap();
        let s = |k: &str| r[k].as_str().unwrap();
        let got = g.score(
            &url(s("src")),
            &url(s("dst")),
            s("anchor"),
            r["nofollow"].as_bool().unwrap(),
        );
        let diff = (f64::from(got) - r["p"].as_f64().unwrap()).abs();
        assert!(diff < 1e-4, "{}: Rust {got}, Python {}", s("dst"), r["p"]);
        worst = worst.max(diff);
        n += 1;
    }
    assert!(n > 1000, "only {n} links");
    println!("{n} links, largest difference {worst:.2e}");
}
