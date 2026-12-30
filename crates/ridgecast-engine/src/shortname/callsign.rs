//! Amateur radio callsign recognition.
//!
//! Callsigns are protected exactly, as one unit, with a separator kept on
//! both sides. The recognizer accepts the usual written variations:
//!
//! - any letter case: `W7ABC`, `w7abc`
//! - prefixes of one to three characters, including digit-first ones:
//!   `K7A`, `W1AW`, `4X1AB`, `2E0ABC`, `3DA0RU`
//! - operating-location prefixes and portable suffixes after a slash:
//!   `VE7/W7ABC`, `W7ABC/P`, `/M`, `/MM`, `/AM`, `/QRP`, `/7`,
//!   `KH6/W7ABC/P`
//! - APRS-style SSIDs from 0 to 15: `W7ABC-9`, `VE7/W7ABC-12`
//! - the ways people write zero: `KØABC`, `Kø`, `K∅ABC`, `K⌀ABC`, a zero or
//!   letter O with a combining slash, and full-width characters (`Ｗ７ＡＢＣ`)
//!
//! Every callsign contains a digit, so the tokenizer already keeps one in a
//! single letters-and-digits token; this module names it as a callsign and
//! makes the slashed-zero forms count as digits so they stay together.

use unicode_normalization::UnicodeNormalization;

/// A cluster written for the digit zero: `Ø`, `ø`, `∅`, `⌀`, or `0`/`O`/`o`
/// with a combining slash.
pub fn is_zero_variant(cluster: &str) -> bool {
    matches!(
        cluster,
        "Ø" | "ø"
            | "∅"
            | "⌀"
            | "0\u{338}"
            | "0\u{337}"
            | "O\u{338}"
            | "O\u{337}"
            | "o\u{338}"
            | "o\u{337}"
    )
}

/// A non-ASCII cluster that stands for a digit: a zero variant or a
/// full-width digit.
pub fn is_digit_variant(cluster: &str) -> bool {
    is_zero_variant(cluster) || {
        let mut chars = cluster.chars();
        matches!(
            (chars.next(), chars.next()),
            (Some('\u{ff10}'..='\u{ff19}'), None)
        )
    }
}

/// ASCII uppercase with zero variants as `0` and full-width forms folded,
/// or `None` if anything else non-ASCII remains.
fn normalize(text: &str) -> Option<String> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out = String::with_capacity(text.len());
    for cluster in text.graphemes(true) {
        if is_zero_variant(cluster) {
            out.push('0');
        } else {
            out.extend(cluster.nfkc());
        }
    }
    out.make_ascii_uppercase();
    out.is_ascii().then_some(out)
}

/// `PREFIX DIGIT SUFFIX`: a one-to-three character prefix with a letter, one
/// digit, and a one-to-four character suffix ending in a letter.
fn is_base(part: &str) -> bool {
    let bytes = part.as_bytes();
    if !(3..=8).contains(&bytes.len()) || !bytes.iter().all(u8::is_ascii_alphanumeric) {
        return false;
    }
    (1..=3.min(bytes.len() - 2)).any(|digit| {
        let (prefix, suffix) = (&bytes[..digit], &bytes[digit + 1..]);
        bytes[digit].is_ascii_digit()
            && prefix.iter().any(u8::is_ascii_alphabetic)
            && (1..=4).contains(&suffix.len())
            && suffix.last().is_some_and(u8::is_ascii_alphabetic)
    })
}

/// Whether `text`, a whole token, is an amateur radio callsign.
pub fn is_callsign(text: &str) -> bool {
    let Some(normalized) = normalize(text) else {
        return false;
    };
    let body = match normalized.rsplit_once('-') {
        Some((body, ssid))
            if (1..=2).contains(&ssid.len()) && ssid.parse::<u8>().is_ok_and(|ssid| ssid <= 15) =>
        {
            body
        }
        _ => normalized.as_str(),
    };
    let parts: Vec<&str> = body.split('/').collect();
    if parts.len() > 3 {
        return false;
    }
    let Some(base) = parts.iter().position(|part| is_base(part)) else {
        return false;
    };
    // Location prefixes and portable suffixes: short, plain alphanumerics.
    parts.iter().enumerate().all(|(index, part)| {
        index == base
            || ((1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

/// Written variations the tests hold the recognizer and the engine to.
#[cfg(test)]
pub(crate) const VARIATIONS: &[&str] = &[
    "W7ABC",
    "w7abc",
    "KD7XYZ",
    "N0CALL",
    "K7A",
    "W1AW",
    "W100AW",
    "4X1AB",
    "2E0ABC",
    "3DA0RU",
    "VE7/W7ABC",
    "W7ABC/P",
    "W7ABC/M",
    "W7ABC/MM",
    "W7ABC/AM",
    "W7ABC/QRP",
    "W7ABC/7",
    "KH6/W7ABC/P",
    "W7ABC-0",
    "W7ABC-9",
    "W7ABC-15",
    "VE7/W7ABC-12",
    "KØABC",
    "køabc",
    "K∅ABC",
    "K⌀ABC",
    "K0\u{338}ABC",
    "KO\u{338}ABC",
    "Ｗ７ＡＢＣ",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_written_variation_is_a_callsign() {
        for callsign in VARIATIONS {
            assert!(is_callsign(callsign), "{callsign}");
        }
    }

    #[test]
    fn near_misses_are_not_callsigns() {
        for text in [
            "Node12",
            "W7",
            "7ABC",
            "ABC",
            "12",
            "4x4",
            "M1A1",
            "F16",
            "W7ABC-16",
            "W7ABC-123",
            "W7ABC/",
            "/W7ABC",
            "A/B/W7ABC/P",
            "W7ABCDEFG",
            "Café7A",
            "v1.2",
        ] {
            assert!(!is_callsign(text), "{text}");
        }
    }

    #[test]
    fn zero_and_full_width_digits_count_as_digits() {
        for cluster in ["Ø", "ø", "∅", "⌀", "0\u{338}", "O\u{338}", "７"] {
            assert!(is_digit_variant(cluster), "{cluster:?}");
        }
        for cluster in ["O", "0", "o", "É"] {
            assert!(!is_digit_variant(cluster), "{cluster:?}");
        }
    }
}
