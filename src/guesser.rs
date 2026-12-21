//! The link guesser (sub-project 3): the chance that a link leads to a good page, from what the
//! crawler sees before downloading it. It is `ml/guesser.py`'s model, written by
//! `ml/guesser.py export` and computed here as `score` computes it there:
//! sigmoid(b + the words' weights + W2 · relu(W1 · x + b1) + b2), where the words are hashed
//! `kind:word` tokens of the link text and the target URL, and x is the potion-base-8M vector of
//! the link text followed by that of the URL's words.
//!
//! The model directory holds `model.bin` and `tokenizer.json` (potion's). `model.bin`, little-endian:
//! `MCGUESS1`; u32 buckets, max_depth, dim, vocab, hidden; f32 b, b2; f32 w[buckets + 2],
//! W1[hidden × 2·dim] (row by row), b1[hidden], W2[hidden], vectors[vocab × dim].

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};
use tokenizers::Tokenizer;
use url::{Host, Url};

/// What `model.bin` starts with; a new layout gets a new number.
pub const MAGIC: &[u8; 8] = b"MCGUESS1";
/// Priorities of guessed links: p = 1 gives -1, p = 0 gives -1,000,001, so seeds (0) still come
/// first; a score that isn't a number gives `LOWEST`.
pub const LOWEST: i32 = -1_000_002;

// -----------------------------------------------------------------------------

pub struct Guesser {
    tokenizer: Tokenizer,
    unk: Option<u32>,
    buckets: u64,
    max_depth: usize,
    dim: usize,
    hidden: usize,
    b: f32,
    b2: f32,
    w: Vec<f32>,
    w1: Vec<f32>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    vectors: Vec<f32>,
}

// -----------------------------------------------------------------------------

impl Guesser {
    /// Reads a model directory; anything that doesn't fit the layout exactly is refused.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let bad = |what: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {what}", dir.display()),
            )
        };
        let bytes = fs::read(dir.join("model.bin"))
            .map_err(|e| io::Error::new(e.kind(), format!("{}: model.bin: {e}", dir.display())))?;
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| bad(format!("tokenizer.json: {e}")))?;
        tokenizer.with_padding(None);
        tokenizer
            .with_truncation(None)
            .map_err(|e| bad(format!("tokenizer.json: {e}")))?;
        let mut r = Reader(&bytes);
        if r.take(8) != Some(&MAGIC[..]) {
            return Err(bad("model.bin is not a link guesser (wrong start)".into()));
        }
        let short = || bad("model.bin is cut short".into());
        let mut head = [0usize; 5];
        for h in &mut head {
            *h = r.u32().ok_or_else(short)? as usize;
        }
        let [buckets, max_depth, dim, vocab, hidden] = head;
        if buckets == 0 || dim == 0 || hidden == 0 {
            return Err(bad("model.bin has an empty size".into()));
        }
        if vocab != tokenizer.get_vocab_size(true) {
            return Err(bad(format!(
                "model.bin has {vocab} word vectors but tokenizer.json {} words",
                tokenizer.get_vocab_size(true)
            )));
        }
        let (Some(b), Some(b2)) = (r.f32(), r.f32()) else {
            return Err(short());
        };
        let inputs = 2 * dim;
        let w = r.f32s(buckets + 2).ok_or_else(short)?;
        let w1 = r
            .f32s(hidden.checked_mul(inputs).ok_or_else(short)?)
            .ok_or_else(short)?;
        let b1 = r.f32s(hidden).ok_or_else(short)?;
        let w2 = r.f32s(hidden).ok_or_else(short)?;
        let vectors = r
            .f32s(vocab.checked_mul(dim).ok_or_else(short)?)
            .ok_or_else(short)?;
        if !r.0.is_empty() {
            return Err(bad(format!("model.bin has {} bytes too many", r.0.len())));
        }
        let unk = tokenizer.token_to_id("[UNK]");
        Ok(Self {
            tokenizer,
            unk,
            buckets: buckets as u64,
            max_depth,
            dim,
            hidden,
            b,
            b2,
            w,
            w1,
            b1,
            w2,
            vectors,
        })
    }

    // -------------------------------------------------------------------------

    /// The chance, 0 to 1, that the link from `src` to `dst` leads to a good page.
    pub fn score(&self, src: &Url, dst: &Url, anchor: &str, nofollow: bool) -> f32 {
        let mut s = f64::from(self.b);
        for t in tokens(src, dst, anchor, nofollow, self.max_depth) {
            s += f64::from(self.w[(fnv1a(t.as_bytes()) % self.buckets) as usize]);
        }
        let mut x = self.embed(anchor);
        x.extend(self.embed(&url_text(dst)));
        let inputs = x.len();
        let mut net = f64::from(self.b2);
        for (j, row) in self.w1.chunks_exact(inputs).enumerate() {
            let h = f64::from(self.b1[j])
                + row
                    .iter()
                    .zip(&x)
                    .map(|(a, b)| f64::from(*a) * f64::from(*b))
                    .sum::<f64>();
            if h > 0.0 {
                net += f64::from(self.w2[j]) * h;
            }
        }
        debug_assert_eq!(self.w1.len(), self.hidden * inputs);
        (1.0 / (1.0 + (-(s + net)).exp())) as f32
    }

    // -------------------------------------------------------------------------

    /// potion's vector of a text: the average of its word pieces' vectors, unknown pieces left
    /// out, scaled to length 1; zeros if no piece is left.
    fn embed(&self, text: &str) -> Vec<f32> {
        let mut sum = vec![0f64; self.dim];
        let mut n = 0usize;
        if let Ok(enc) = self.tokenizer.encode(text, false) {
            for &id in enc.get_ids() {
                if Some(id) == self.unk {
                    continue;
                }
                let row = &self.vectors[id as usize * self.dim..][..self.dim];
                for (s, v) in sum.iter_mut().zip(row) {
                    *s += f64::from(*v);
                }
                n += 1;
            }
        }
        if n == 0 {
            return vec![0.0; self.dim];
        }
        let norm = sum
            .iter()
            .map(|v| (v / n as f64).powi(2))
            .sum::<f64>()
            .sqrt()
            .max(1e-12);
        sum.iter().map(|v| (v / n as f64 / norm) as f32).collect()
    }
}

// -----------------------------------------------------------------------------

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    // -------------------------------------------------------------------------

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    // -------------------------------------------------------------------------

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    /// `n` floats; checks the length before allocating, so a lying header can't ask for gigabytes.
    fn f32s(&mut self, n: usize) -> Option<Vec<f32>> {
        let raw = self.take(n.checked_mul(4)?)?;
        Some(
            raw.as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect(),
        )
    }
}

// -----------------------------------------------------------------------------

/// FNV-1a, 64-bit.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Runs of ASCII letters and digits, lowercased.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
}

/// The host as Python's `urlsplit(url).hostname` gives it: lowercase, IPv6 without brackets.
pub fn hostname(url: &Url) -> String {
    match url.host() {
        Some(Host::Domain(d)) => d.to_ascii_lowercase(),
        Some(Host::Ipv4(a)) => a.to_string(),
        Some(Host::Ipv6(a)) => a.to_string(),
        None => String::new(),
    }
}

/// The link's `kind:word` tokens, each once (`ml/guesser.py` `tokens`).
pub fn tokens(
    src: &Url,
    dst: &Url,
    anchor: &str,
    nofollow: bool,
    max_depth: usize,
) -> BTreeSet<String> {
    let host = hostname(dst);
    let path = dst.path();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let last = segs.last().copied().unwrap_or("");
    let ending = last
        .rsplit_once('.')
        .map_or(String::new(), |(_, e)| e.to_lowercase());
    let mut t: BTreeSet<String> = words(anchor).map(|w| format!("a:{w}")).collect();
    if t.is_empty() {
        t.insert("a:".into());
    }
    t.extend(words(&host).map(|w| format!("h:{w}")));
    t.extend(words(path).map(|w| format!("p:{w}")));
    t.extend(words(dst.query().unwrap_or("")).map(|w| format!("q:{w}")));
    t.insert(format!("x:{ending}"));
    t.insert(format!("d:{}", segs.len().min(max_depth)));
    t.insert(
        if host == hostname(src) {
            "s:same"
        } else {
            "s:other"
        }
        .into(),
    );
    if nofollow {
        t.insert("nofollow".into());
    }
    t
}

/// The URL's words, host then path then query, for the encoder (`url_text`).
pub fn url_text(url: &Url) -> String {
    let words: Vec<String> = words(&hostname(url))
        .chain(words(url.path()))
        .chain(words(url.query().unwrap_or("")))
        .collect();
    words.join(" ")
}

/// Where the crawl looks for the guesser unless told otherwise: `~/mccrawl-data/guesser`.
pub fn default_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join("mccrawl-data").join("guesser"))
}

/// The frontier priority of a link with this chance: higher is fetched sooner, seeds first.
pub fn priority(p: f32) -> i32 {
    if p.is_nan() {
        return LOWEST;
    }
    (f64::from(p.clamp(0.0, 1.0)) * 1e6).round() as i32 - 1_000_001
}
