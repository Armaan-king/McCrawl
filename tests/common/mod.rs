//! Link-guesser model directories for tests: a word-piece tokenizer, and a model that only
//! weighs whole tokens (no word vectors, no network), so its scores are easy to predict.
#![allow(dead_code)]

use mccrawl::guesser::{MAGIC, fnv1a};
use std::{fs, path::Path};

/// Word slots of `word_model`: small, and still few collisions among a test's tokens.
pub const BUCKETS: u32 = 1 << 16;

/// A BERT word-piece tokenizer like potion's (lowercasing, punctuation split, `##` pieces).
pub fn write_tokenizer(dir: &Path, vocab: &[&str]) {
    let vocab: serde_json::Map<String, serde_json::Value> = vocab
        .iter()
        .enumerate()
        .map(|(i, w)| (w.to_string(), serde_json::json!(i)))
        .collect();
    let json = serde_json::json!({
        "version": "1.0", "truncation": null, "padding": null, "added_tokens": [],
        "normalizer": {"type": "BertNormalizer", "clean_text": true, "handle_chinese_chars": true,
                       "strip_accents": null, "lowercase": true},
        "pre_tokenizer": {"type": "BertPreTokenizer"}, "post_processor": null, "decoder": null,
        "model": {"type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
                  "max_input_chars_per_word": 100, "vocab": vocab}
    });
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("tokenizer.json"), json.to_string()).unwrap();
}

/// A model scoring sigmoid(sum of the weights of the link's tokens): `weights` gives some tokens
/// (`a:good`, `p:docs`, ...) a weight; every other token weighs 0.
pub fn word_model(dir: &Path, weights: &[(&str, f32)]) {
    let (dim, hidden) = (1u32, 1u32);
    let mut w = vec![0f32; BUCKETS as usize + 2];
    for (token, weight) in weights {
        w[(fnv1a(token.as_bytes()) % u64::from(BUCKETS)) as usize] = *weight;
    }
    let mut v = MAGIC.to_vec();
    for n in [BUCKETS, 6, dim, 1, hidden] {
        v.extend(n.to_le_bytes());
    }
    let w1 = vec![0f32; (hidden * 2 * dim) as usize];
    for f in [0.0, 0.0]
        .iter()
        .chain(&w)
        .chain(&w1)
        .chain(&[0.0, 0.0, 0.0])
    {
        v.extend(f.to_le_bytes()); // b, b2; w; W1; b1, W2, the one word vector
    }
    write_tokenizer(dir, &["[UNK]"]);
    fs::write(dir.join("model.bin"), v).unwrap();
}
