//! Isolated test driver. Same source for the pinned reference and the product.
#![forbid(unsafe_code)]

use headroom_core::transforms::text_crusher::TextCrusher;
use std::io::{self, Read, Write};

fn main() {
    const LIMIT: usize = 2 * 1024 * 1024;
    let mut buffer = String::new();
    io::stdin().take((LIMIT + 1) as u64).read_to_string(&mut buffer).unwrap();
    assert!(buffer.len() <= LIMIT && buffer.ends_with('\0'));
    let mut fields = buffer.split_terminator('\0');
    let mut out = io::BufWriter::new(io::stdout().lock());
    let engine = TextCrusher::default();
    let mut produced = 0usize;
    for index in 0..1054 {
        let ratio = fields.next().unwrap();
        let ratio = if ratio == "-" {
            None
        } else {
            let v = ratio.parse::<f64>().unwrap();
            assert!(v.is_finite());
            Some(v)
        };
        let query = fields.next().unwrap();
        let text = fields.next().unwrap();
        assert!(text.len() <= 131_073 && query.len() <= 1025);
        let result = engine.compress(text, query, ratio);
        assert!(result.compressed.len() <= 262_144 && !result.compressed.contains('\0'));
        assert!(result.compression_ratio.is_finite());
        produced += result.compressed.len() + 128;
        assert!(produced <= 4 * 1024 * 1024);
        write!(
            out,
            "{index}\0{}\0{}\0{}\0{:016x}\0{}\0{}\0",
            result.compressed,
            result.original_tokens,
            result.compressed_tokens,
            result.compression_ratio.to_bits(),
            result.kept_segments,
            result.total_segments,
        ).unwrap();
    }
    assert!(fields.next().is_none());
    out.flush().unwrap();
}
