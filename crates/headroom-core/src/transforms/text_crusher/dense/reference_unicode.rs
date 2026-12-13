//! Match the v0.46.0 scoring profile on the MSRV without changing spelling.
//! Use native behavior on other compilers. Only Unicode 16 needs the delta.

#[path = "unicode_delta.rs"]
mod delta;

const PROJECT: bool = matches!(char::UNICODE_VERSION, (16, 0, 0));

#[inline]
fn lookup(c: char) -> (u8, i32, char) {
    if PROJECT && !c.is_ascii() {
        return delta::lookup(c);
    }
    (0, 0, c)
}

pub(super) trait ReferenceChar {
    fn is_alphabetic_046(&self) -> bool;
    fn is_alphanumeric_046(&self) -> bool;
    fn is_uppercase_046(&self) -> bool;
    fn lower_046(self) -> std::char::ToLowercase;
}

impl ReferenceChar for char {
    #[inline]
    fn is_alphabetic_046(&self) -> bool {
        self.is_alphabetic() || lookup(*self).0 & 1 != 0
    }

    #[inline]
    fn is_alphanumeric_046(&self) -> bool {
        self.is_alphanumeric() || lookup(*self).0 & 2 != 0
    }

    #[inline]
    fn is_uppercase_046(&self) -> bool {
        self.is_uppercase() || lookup(*self).0 & 4 != 0
    }

    #[inline]
    fn lower_046(self) -> std::char::ToLowercase {
        let offset = lookup(self).1;
        let folded = if offset == 0 {
            self
        } else {
            char::from_u32((self as u32).wrapping_add_signed(offset))
                .expect("validated scalar mapping")
        };
        folded.to_lowercase()
    }
}

pub(super) trait ReferenceStr {
    fn lower_046(&self) -> String;
}

impl ReferenceStr for str {
    fn lower_046(&self) -> String {
        if !PROJECT || self.is_ascii() {
            return self.to_lowercase();
        }
        if !self.contains('Σ') {
            return self.chars().flat_map(ReferenceChar::lower_046).collect();
        }
        // Rust string lowercasing (unlike char lowercasing) handles final
        // sigma contextually. Project changed Cased / Case_Ignorable classes
        // for that decision only. All changed mappings are one scalar wide;
        // unchanged expansions such as U+0130 stay aligned on both sides.
        let context: String = self.chars().map(|c| lookup(c).2).collect();
        let lower = context.to_lowercase();
        let mut context_chars = lower.chars();
        let mut result = String::with_capacity(self.len());
        for c in self.chars() {
            for mapped in c.lower_046() {
                let contextual = context_chars.next().expect("aligned context");
                result.push(if c == 'Σ' { contextual } else { mapped });
            }
        }
        assert!(context_chars.next().is_none());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_profile_is_transparent() {
        if !PROJECT {
            let sample = "𖺠𖺡Σ AΣ\u{1acf}A İÆΟΣ";
            assert_eq!(sample.lower_046(), sample.to_lowercase());
            for c in sample.chars() {
                assert_eq!(c.is_alphabetic_046(), c.is_alphabetic());
                assert_eq!(c.is_alphanumeric_046(), c.is_alphanumeric());
                assert_eq!(c.is_uppercase_046(), c.is_uppercase());
                assert!(c.lower_046().eq(c.to_lowercase()));
            }
        }
    }

    #[test]
    fn reference_casing_and_word_properties() {
        if !matches!(char::UNICODE_VERSION, (16, 0, 0) | (18, 0, 0)) {
            return;
        }
        let c = '\u{16ea0}';
        assert!(c.is_alphabetic_046() && c.is_uppercase_046());
        assert!('\u{11de0}'.is_alphanumeric_046());
        assert!(!'\u{11de0}'.is_alphabetic_046());
        assert!(!'\u{16eb9}'.is_alphanumeric_046());
        assert!(!'\u{16eba}'.is_alphanumeric_046());
        assert_eq!("İ\u{16ea0}Σ".lower_046(), "i\u{307}\u{16ebb}ς");
        assert_eq!("AΣ\u{1acf}A".lower_046(), "aσ\u{1acf}a");
        assert_eq!("Σ\u{16ea0}Σ\u{16ebb}".lower_046(), "σ\u{16ebb}σ\u{16ebb}");
    }
}
