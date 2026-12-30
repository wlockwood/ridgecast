//! Structural protection: which tokens are exact, and which may not be edited
//! mechanically.
//!
//! Protection is a set of independent permissions rather than one flag.
//! Dictionary matching adds the direction and terminal-form permissions later
//! (see `dictionary::matching`), because only the dictionary knows them.

use std::ops::Range;

use super::error::ShortenError;
use super::tokenize::{TokenDocument, TokenKind};
use super::unicode::lookup_key;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Protection {
    /// The original substring must survive unchanged.
    pub exact: bool,
    /// No character-level shortening; only an explicit approved chain.
    pub no_mechanical: bool,
    /// A direction unit: it must stay represented, and a separator between
    /// two of them must stay.
    pub direction: bool,
    /// Cannot be deleted, even by an application redundancy rule.
    pub must_represent: bool,
    /// Inside a caller-protected span. Separators inside one stay as well.
    pub user: bool,
    /// An amateur radio callsign (see `callsign`): exact, and kept apart
    /// from neighboring letters, digits, and numeric punctuation.
    pub callsign: bool,
}

/// Validates caller spans (byte offsets) against grapheme boundaries and each
/// other, returning them sorted. Identical duplicates are merged; any other
/// overlap is an error.
pub fn validate_spans(
    document: &TokenDocument,
    spans: &[Range<usize>],
) -> Result<Vec<Range<usize>>, ShortenError> {
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|span| (span.start, span.end));
    sorted.dedup();
    let invalid = |span: &Range<usize>, reason| ShortenError::InvalidSpan {
        start: span.start,
        end: span.end,
        reason,
    };
    for span in &sorted {
        if span.start >= span.end {
            return Err(invalid(span, "empty or reversed"));
        }
        if span.end > document.source.len() {
            return Err(invalid(span, "past the end of the label"));
        }
        if !document.is_boundary(span.start) || !document.is_boundary(span.end) {
            return Err(invalid(span, "cuts a grapheme cluster"));
        }
    }
    for pair in sorted.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(invalid(&pair[1], "overlaps another span"));
        }
    }
    Ok(sorted)
}

/// Computes per-token protection. `exact_words` holds lookup keys of words
/// that are preserved whole-token (`alt`); it never matches inside a word.
pub fn protect(
    document: &TokenDocument,
    spans: &[Range<usize>],
    exact_words: &[String],
) -> Vec<Protection> {
    document
        .tokens
        .iter()
        .enumerate()
        .map(|(index, token)| {
            let mut protection = Protection::default();
            let text = document.text(index);
            match token.kind {
                TokenKind::Number | TokenKind::Identifier => protection.exact = true,
                TokenKind::Opaque => {
                    protection.no_mechanical = true;
                    protection.exact = token.has_digit;
                }
                TokenKind::Word => {
                    if exact_words.iter().any(|word| *word == lookup_key(text)) {
                        protection.exact = true;
                    }
                    // An all-caps word may be an acronym or code (PDX, WA).
                    if token.graphemes >= 2 && text.chars().all(|c| !c.is_ascii_lowercase()) {
                        protection.no_mechanical = true;
                    }
                }
                TokenKind::Space | TokenKind::Symbol => {}
            }
            // Every callsign has a digit, so only these kinds can hold one.
            if matches!(token.kind, TokenKind::Identifier | TokenKind::Opaque)
                && super::callsign::is_callsign(text)
            {
                protection.callsign = true;
                protection.exact = true;
            }
            if spans
                .iter()
                .any(|span| token.span.start < span.end && span.start < token.span.end)
            {
                protection.user = true;
                protection.exact = true;
            }
            if protection.exact {
                protection.no_mechanical = true;
                protection.must_represent = true;
            }
            protection
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tokenize::tokenize;
    use super::super::unicode::PinnedSegmenter;
    use super::*;

    fn exact_texts(input: &str, spans: &[Range<usize>]) -> Vec<String> {
        let doc = tokenize(input, &PinnedSegmenter);
        let spans = validate_spans(&doc, spans).unwrap();
        let protection = protect(&doc, &spans, &["alt".to_string()]);
        (0..doc.tokens.len())
            .filter(|&t| protection[t].exact && doc.tokens[t].kind != TokenKind::Space)
            .map(|t| doc.text(t).to_string())
            .collect()
    }

    #[test]
    fn numbers_identifiers_and_alt_are_exact_in_order() {
        assert_eq!(
            exact_texts("007 1.2 1 2 W7ABC-12 Node12 Alt ALT", &[]),
            ["007", "1.2", "1", "2", "W7ABC-12", "Node12", "Alt", "ALT"]
        );
    }

    #[test]
    fn alt_is_whole_token_only() {
        assert!(exact_texts("Saltwater Altitude Basalt", &[]).is_empty());
    }

    #[test]
    fn caller_spans_protect_whole_tokens_next_to_emoji() {
        let input = "📡Ridge Top";
        let start = "📡".len();
        let ridge = start..start + 5;
        assert_eq!(exact_texts(input, std::slice::from_ref(&ridge)), ["Ridge"]);
    }

    #[test]
    fn malformed_and_overlapping_spans_are_rejected() {
        let doc = tokenize("Cafe\u{301} Ridge", &PinnedSegmenter);
        let rejects = |span: Range<usize>| validate_spans(&doc, &[span]).is_err();
        assert!(rejects(3..3));
        assert!(rejects(0..4), "cuts e + accent");
        assert!(rejects(0..100));
        assert!(validate_spans(&doc, &[0..7, 6..12]).is_err());
        assert_eq!(validate_spans(&doc, &[0..6, 0..6]).unwrap(), vec![0..6]);
    }

    #[test]
    fn all_caps_words_are_not_mechanically_edited() {
        let doc = tokenize("PDX Cedar", &PinnedSegmenter);
        let protection = protect(&doc, &[], &[]);
        assert!(protection[0].no_mechanical);
        assert!(!protection[0].exact);
        assert!(!protection[2].no_mechanical);
    }
}
