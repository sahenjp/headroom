//! Local same-compiler differential driver. The verifier places this file
//! next to four checksum-verified upstream modules, not the adapter sources.
#![forbid(unsafe_code)]
#![allow(dead_code, unused_imports)]

mod config;
mod crusher;
mod relevance {
    mod base;
    mod bm25;
    pub use base::{default_batch_score, RelevanceScore, RelevanceScorer};
    pub use bm25::BM25Scorer;
}

use serde_json::{json, Value};
use std::io::{self, BufRead};

fn main() {
    for line in io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = crusher::TextCrusher::default().compress(
            req["content"].as_str().unwrap(),
            req["context"].as_str().unwrap_or(""),
            req["target_ratio"].as_f64(),
        );
        println!(
            "{}",
            json!({
                "compressed": result.compressed,
                "original_tokens": result.original_tokens,
                "compressed_tokens": result.compressed_tokens,
                "compression_ratio": result.compression_ratio,
                "kept_segments": result.kept_segments,
                "total_segments": result.total_segments,
            })
        );
    }
}
