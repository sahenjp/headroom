//! Offline scalar probe. Compile directly with the two specified rustc builds.
#![forbid(unsafe_code)]

use std::io::{self, Write};

#[cfg(projection)]
#[path = "../src/reference_unicode.rs"]
mod reference_unicode;

#[cfg(projection)]
use reference_unicode::{ReferenceChar, ReferenceStr};

#[cfg(not(projection))]
fn lower(s: &str) -> String {
    s.to_lowercase()
}

#[cfg(projection)]
fn lower(s: &str) -> String {
    s.lower_046()
}

fn main() {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let (major, minor, patch) = char::UNICODE_VERSION;
    out.write_all(&[major, minor, patch]).unwrap();
    for c in (0..=char::MAX as u32).filter_map(char::from_u32) {
        #[cfg(not(projection))]
        let (alpha, alnum, upper, mapped) = (
            c.is_alphabetic(),
            c.is_alphanumeric(),
            c.is_uppercase(),
            c.to_lowercase(),
        );
        #[cfg(projection)]
        let (alpha, alnum, upper, mapped) = (
            c.is_alphabetic_046(),
            c.is_alphanumeric_046(),
            c.is_uppercase_046(),
            c.lower_046(),
        );

        // Classify context from both directions of the final-sigma rule.
        // Cased => non-final in both suffixes, ignorable => look beyond c.
        let cased = lower(&format!("AΣ{c}")).chars().nth(1) == Some('σ');
        let either = lower(&format!("AΣ{c}A")).chars().nth(1) == Some('σ');
        assert!(!cased || either);
        assert_eq!(lower(&format!("{c}Σ")).ends_with('ς'), cased);
        assert_eq!(lower(&format!("A{c}Σ")).ends_with('ς'), either);
        assert!(lower(&c.to_string()).chars().eq(mapped.clone()));

        let flags = u8::from(alpha)
            | u8::from(alnum) << 1
            | u8::from(upper) << 2
            | u8::from(c.is_whitespace()) << 3
            | u8::from(cased) << 4
            | u8::from(either) << 5;
        out.write_all(&[flags]).unwrap();
        let mut codepoints = [u32::MAX; 3];
        for (i, lower) in mapped.enumerate() {
            codepoints[i] = lower as u32;
        }
        for point in codepoints {
            out.write_all(&point.to_le_bytes()).unwrap();
        }
    }
}
