// Ported from cpp-baseline/extension/icu/collation @ rust-port-baseline
//
//! The ICU extension's collations: its own Unicode Collation Algorithm with the CLDR tailorings of 140 locales
//! (CLDR release 48, UCD 17.0.0), carried as data and not taken from the ICU library.

mod collator;
mod data;
pub mod functions;
mod index;
mod normalizer;

pub use collator::{CaseFirst, CollationBuffer, Collator, Settings, Strength};

#[cfg(test)]
mod tests {
    use super::*;

    /// The sort key in hexadecimal, as `icu_sort_key` writes it.
    fn key(text: &str, collation: &str) -> String {
        let collator = Collator::new(collation);
        let mut buffer = CollationBuffer::default();
        collator.sort_key(text.as_bytes(), &mut buffer).unwrap();
        let key = &buffer.key[..buffer.key.len() - 1];
        key.iter().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn sort_keys_match_the_baseline() {
        // from `SELECT icu_sort_key(text, collation)` in the baseline
        let cases = [
            ("Göthe", "de", "37475139330144960701DC09"),
            ("Goethe", "de", "374733513933010A01DC09"),
            ("Æble", "da", "5E79042D4133010801060287"),
            ("côté", "fr_ca", "2F4751330188448E06010A"),
            ("a-b c", "th", "2B2D2F01070107"),
            ("æ", "icu_noaccent", "2B3301700501C5D3"),
            ("Ş", "ro", "500404010501C602"),
            ("更新連絡先", "ja", "7091CA7B46A29781FD955BF47DFC0D01090109"),
            ("한국어", "ko", "282A67B90681B31C6F010C010C"),
            ("Ab", "da", "2B2D0106011C85"),
            ("ǅx", "mt", "315D59014490050122D3E085"),
            ("ch", "cs", "3A040401050105"),
            ("a\u{301}\u{323}", "vi", "2B01458BC08B810107"),
            ("Abc", "cu", "2B2D2F0107011401DC06"),
            ("x", "xx", "5901050105"),
        ];
        for (text, collation, expected) in cases {
            assert_eq!(key(text, collation), expected, "{text} under {collation}");
        }
    }

    #[test]
    fn collations_are_listed() {
        assert_eq!(Collator::collations().count(), 140);
        assert!(Collator::has_collation("DE_AT"));
        assert!(!Collator::has_collation("duck"));
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        let mut buffer = CollationBuffer::default();
        let error = Collator::new("de").sort_key(b"\xC3(", &mut buffer).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Data Corruption Error: Invalid UTF-8 in collation input"
        );
    }
}
