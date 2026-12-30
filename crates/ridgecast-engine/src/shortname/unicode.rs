//! Grapheme measurement, the input resource guard, and lookup keys.
//!
//! Lengths are counted in extended grapheme clusters (UAX #29), the usual
//! programmatic stand-in for "characters a reader sees". The segmenter is a
//! pinned crate rather than whatever the platform offers, so a label measures
//! the same everywhere. Upgrading it is a behavior change: the tests below pin
//! both the crate's Unicode version and its agreement with the matching
//! conformance file.

use std::fmt::Debug;

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use super::error::ShortenError;

/// Inputs longer than this (in UTF-16 code units) are rejected before any
/// segmentation, which bounds work on a single enormous combining sequence.
pub const MAX_INPUT_UTF16_UNITS: usize = 16_384;

/// Splits text into grapheme clusters under a recorded profile.
pub trait GraphemeAdapter: Debug + Send + Sync {
    /// Identifies the segmentation profile; part of every result's profile ID.
    fn id(&self) -> &str;
    /// Returns the clusters in order; concatenated they reproduce `text` exactly.
    fn split<'a>(&self, text: &'a str) -> Vec<&'a str>;
    fn count(&self, text: &str) -> usize {
        self.split(text).len()
    }
    /// Byte offsets of every cluster boundary, including 0 and `text.len()`.
    fn boundaries(&self, text: &str) -> Vec<usize> {
        let mut offsets = Vec::new();
        let mut at = 0;
        for cluster in self.split(text) {
            offsets.push(at);
            at += cluster.len();
        }
        offsets.push(at);
        offsets
    }
}

/// The reference profile: `unicode-segmentation` 1.13.3, Unicode 17.0.0.
#[derive(Debug, Clone, Copy, Default)]
pub struct PinnedSegmenter;

impl PinnedSegmenter {
    pub const ID: &'static str = "unicode-segmentation@1.13.3/unicode-17.0.0";
}

impl GraphemeAdapter for PinnedSegmenter {
    fn id(&self) -> &str {
        Self::ID
    }

    fn split<'a>(&self, text: &'a str) -> Vec<&'a str> {
        text.graphemes(true).collect()
    }

    fn count(&self, text: &str) -> usize {
        text.graphemes(true).count()
    }
}

/// Rejects input over the resource guard. Rust strings are always valid
/// UTF-8, so the malformed-surrogate case of the original contract cannot
/// reach this API.
pub fn validate_input(text: &str) -> Result<(), ShortenError> {
    // Each char is one or two UTF-16 units, so a byte count at or under the
    // limit needs no closer look.
    if text.len() <= MAX_INPUT_UTF16_UNITS {
        return Ok(());
    }
    let utf16_units = text.encode_utf16().count();
    if utf16_units > MAX_INPUT_UTF16_UNITS {
        return Err(ShortenError::InputTooLong {
            utf16_units,
            limit: MAX_INPUT_UTF16_UNITS,
        });
    }
    Ok(())
}

/// The comparison key for dictionary lookups and collision checks: NFC plus
/// ASCII case folding. It never alters the text that is returned to callers,
/// and non-ASCII case variants need their own dictionary entries.
pub fn lookup_key(text: &str) -> String {
    let mut key: String = text.nfc().collect();
    key.make_ascii_lowercase();
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a GraphemeBreakTest file into (text, expected boundaries).
    fn conformance_cases(source: &str) -> Vec<(String, Vec<usize>)> {
        source
            .lines()
            .filter_map(|line| {
                let data = line.split('#').next()?.trim();
                if data.is_empty() {
                    return None;
                }
                let mut text = String::new();
                let mut boundaries = Vec::new();
                for part in data.split_whitespace() {
                    match part {
                        "÷" => boundaries.push(text.len()),
                        "×" => {}
                        hex => text
                            .push(char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap()),
                    }
                }
                Some((text, boundaries))
            })
            .collect()
    }

    fn disagreements(source: &str) -> (usize, usize) {
        let cases = conformance_cases(source);
        let failed = cases
            .iter()
            .filter(|(text, expected)| &PinnedSegmenter.boundaries(text) != expected)
            .count();
        (cases.len(), failed)
    }

    #[test]
    fn the_pinned_crate_is_the_documented_unicode_version() {
        // A dependency bump that moves the Unicode version must fail here so
        // the profile ID and conformance fixture are updated with it.
        assert_eq!(unicode_segmentation::UNICODE_VERSION, (17, 0, 0));
    }

    #[test]
    fn the_segmenter_passes_the_full_unicode_17_conformance_file() {
        let (total, failed) = disagreements(include_str!(
            "../../../../tests/fixtures/shortname/GraphemeBreakTest-17.0.0.txt"
        ));
        assert!(total > 700, "fixture looks truncated: {total} cases");
        assert_eq!(failed, 0, "{failed} of {total} Unicode 17 cases disagree");
    }

    #[test]
    fn unicode_18_differences_are_recorded_not_claimed() {
        // The profile is Unicode 17. This records how far it is from the 18.0
        // reference so an upgrade review starts from a known number; it is
        // not a claim of 18.0 conformance.
        let (total, failed) = disagreements(include_str!(
            "../../../../tests/fixtures/shortname/GraphemeBreakTest-18.0.0.txt"
        ));
        assert_eq!((total, failed), UNICODE_18_RECORDED);
    }

    /// (cases, disagreements) for the 18.0.0 file; see the module docs in
    /// `src/shortname/mod.rs`.
    const UNICODE_18_RECORDED: (usize, usize) = (853, 10);

    #[test]
    fn user_perceived_characters_count_once() {
        assert_eq!(PinnedSegmenter.count("e\u{301}"), 1);
        assert_eq!(PinnedSegmenter.count("👨‍👩‍👧‍👦"), 1);
        assert_eq!(PinnedSegmenter.count("🇺🇸"), 1);
        assert_eq!(PinnedSegmenter.count("\r\n"), 1);
        assert_eq!(PinnedSegmenter.count(""), 0);
    }

    #[test]
    fn the_resource_guard_rejects_rather_than_truncates() {
        assert!(validate_input(&"a".repeat(MAX_INPUT_UTF16_UNITS)).is_ok());
        assert_eq!(
            validate_input(&"a".repeat(MAX_INPUT_UTF16_UNITS + 1)),
            Err(ShortenError::InputTooLong {
                utf16_units: MAX_INPUT_UTF16_UNITS + 1,
                limit: MAX_INPUT_UTF16_UNITS,
            })
        );
        // One base letter with a huge run of combining marks is one grapheme
        // but still hits the guard.
        let giant = format!("e{}", "\u{301}".repeat(MAX_INPUT_UTF16_UNITS));
        assert!(validate_input(&giant).is_err());
        // Three bytes per char but one UTF-16 unit each: under the guard.
        assert!(validate_input(&"\u{301}".repeat(MAX_INPUT_UTF16_UNITS)).is_ok());
    }

    #[test]
    fn lookup_keys_fold_ascii_case_and_compose_but_do_not_strip_accents() {
        assert_eq!(lookup_key("MounTAIN"), "mountain");
        assert_eq!(lookup_key("Cafe\u{301}"), lookup_key("Café"));
        assert_ne!(lookup_key("Café"), lookup_key("Cafe"));
        // Non-ASCII case is not folded implicitly.
        assert_ne!(lookup_key("É"), lookup_key("é"));
    }
}
