//! Lossless tokenization with source spans.
//!
//! Tokens are built from whole grapheme clusters and cover the input exactly,
//! so concatenating their source slices reproduces it byte for byte. Nothing
//! here changes visible text.

use std::ops::Range;

use super::unicode::GraphemeAdapter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// A run of ASCII whitespace clusters.
    Space,
    /// ASCII letters, possibly joined by internal apostrophes or hyphens.
    Word,
    /// A letter run containing any non-ASCII cluster. Matched only by an
    /// explicit dictionary key and never edited character by character.
    Opaque,
    /// Digits with an optional attached sign and internal `.`, `/`, `,`, `:`
    /// or `-` (`007`, `-12`, `1.2`, `1/2`).
    Number,
    /// ASCII letters and digits together (`Node12`, `W7ABC-12`, `v1.2`).
    Identifier,
    /// Any other single cluster: punctuation, symbols, emoji, non-ASCII
    /// spaces.
    Symbol,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// Stable within one prepared label: the token's position.
    pub id: u32,
    pub kind: TokenKind,
    /// UTF-8 byte offsets into the original input.
    pub span: Range<usize>,
    pub graphemes: u32,
    /// Contains a digit, counting slashed zeros and full-width digits; an
    /// opaque token with one is treated as an identifier for protection and
    /// joins.
    pub has_digit: bool,
}

#[derive(Debug, Clone)]
pub struct TokenDocument {
    pub source: String,
    pub tokens: Vec<Token>,
    /// Every grapheme boundary of `source`, as byte offsets.
    pub boundaries: Vec<usize>,
}

impl TokenDocument {
    pub fn text(&self, token: usize) -> &str {
        &self.source[self.tokens[token].span.clone()]
    }

    pub fn is_boundary(&self, offset: usize) -> bool {
        self.boundaries.binary_search(&offset).is_ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Letter,
    Digit,
    /// A non-ASCII digit: a slashed zero (`Ø`, `∅`) or a full-width digit.
    /// Keeps callsigns such as `KØABC` in one token.
    DigitVariant,
    /// A letter or digit cluster that is not a single ASCII character.
    OtherAlnum,
    Connector(char),
    Other,
}

impl Class {
    fn is_alnum(self) -> bool {
        matches!(
            self,
            Self::Letter | Self::Digit | Self::DigitVariant | Self::OtherAlnum
        )
    }

    fn is_digit(self) -> bool {
        matches!(self, Self::Digit | Self::DigitVariant)
    }
}

/// Classifies one grapheme cluster. Only single-character ASCII clusters are `Letter`, `Digit`
/// or `Connector`; a cluster with a combining mark (`e` + U+0301) falls through to `OtherAlnum`.
fn classify(cluster: &str) -> Class {
    if cluster.chars().all(|c| c.is_ascii_whitespace()) {
        return Class::Space;
    }
    if super::callsign::is_digit_variant(cluster) {
        return Class::DigitVariant;
    }
    let mut chars = cluster.chars();
    let first = chars.next().unwrap_or(' ');
    let single = chars.next().is_none();
    match first {
        c if single && c.is_ascii_alphabetic() => Class::Letter,
        c if single && c.is_ascii_digit() => Class::Digit,
        c @ ('\'' | '\u{2019}' | '-' | '+' | '.' | '/' | ',' | ':') if single => {
            Class::Connector(c)
        }
        c if c.is_alphanumeric() => Class::OtherAlnum,
        _ => Class::Other,
    }
}

/// Splits `input` into tokens. Identifiers and structured numbers are found
/// before ordinary words, and camel case is not split: `CedarCrk` is one
/// opaque-to-the-dictionary word.
pub fn tokenize(input: &str, adapter: &dyn GraphemeAdapter) -> TokenDocument {
    let clusters = adapter.split(input);
    let mut starts = Vec::with_capacity(clusters.len() + 1);
    let mut at = 0;
    for cluster in &clusters {
        starts.push(at);
        at += cluster.len();
    }
    starts.push(at);
    let classes: Vec<Class> = clusters.iter().map(|c| classify(c)).collect();

    let mut tokens = Vec::new();
    let mut push = |kind, first: usize, end: usize, has_digit| {
        tokens.push(Token {
            id: tokens.len() as u32,
            kind,
            span: starts[first]..starts[end],
            graphemes: (end - first) as u32,
            has_digit,
        });
    };

    let mut i = 0;
    while i < classes.len() {
        let class = classes[i];
        if class == Class::Space {
            let mut end = i + 1;
            while end < classes.len() && classes[end] == Class::Space {
                end += 1;
            }
            push(TokenKind::Space, i, end, false);
            i = end;
            continue;
        }

        // A leading `-`/`+` is a sign only before an ASCII digit and not glued to a preceding
        // alphanumeric, so `Rock-12` stays one identifier but ` -12` is a number.
        let signed = matches!(class, Class::Connector('-' | '+'))
            && classes.get(i + 1) == Some(&Class::Digit)
            && (i == 0 || !classes[i - 1].is_alnum());
        if !(class.is_alnum() || signed) {
            push(TokenKind::Symbol, i, i + 1, false);
            i += 1;
            continue;
        }

        let (mut letter, mut digit, mut other) = (false, false, false);
        let mut end = i;
        if signed {
            end += 1;
        }
        while end < classes.len() {
            match classes[end] {
                Class::Letter => letter = true,
                Class::Digit | Class::DigitVariant => digit = true,
                Class::OtherAlnum => other = true,
                Class::Connector(c) => {
                    // A connector only joins when an alphanumeric follows, so trailing
                    // punctuation (`Mt.`, `Portland,`) stays a separate symbol. `.` `/` `,` `:`
                    // join only inside numbers; `+` never joins mid-token.
                    let Some(&next) = classes.get(end + 1) else {
                        break;
                    };
                    let joins = next.is_alnum()
                        && match c {
                            '\'' | '\u{2019}' | '-' => true,
                            '.' | '/' | ',' | ':' => digit || next.is_digit(),
                            _ => false,
                        };
                    if !joins {
                        break;
                    }
                }
                _ => break,
            }
            end += 1;
        }
        let kind = if other {
            TokenKind::Opaque
        } else if digit && letter {
            TokenKind::Identifier
        } else if digit {
            TokenKind::Number
        } else {
            TokenKind::Word
        };
        push(kind, i, end, digit);
        i = end;
    }

    TokenDocument {
        source: input.to_string(),
        tokens,
        boundaries: starts,
    }
}

#[cfg(test)]
mod tests {
    use super::super::unicode::PinnedSegmenter;
    use super::*;

    fn kinds(input: &str) -> Vec<(TokenKind, String)> {
        let doc = tokenize(input, &PinnedSegmenter);
        (0..doc.tokens.len())
            .map(|t| (doc.tokens[t].kind, doc.text(t).to_string()))
            .collect()
    }

    fn non_space(input: &str) -> Vec<(TokenKind, String)> {
        kinds(input)
            .into_iter()
            .filter(|(kind, _)| *kind != TokenKind::Space)
            .collect()
    }

    #[test]
    fn source_slices_reproduce_the_input_exactly() {
        for input in [
            "",
            "   ",
            "Cedar   Creek",
            "Cafe\u{301} \u{301}x",
            "O'Brien — Hill (N)",
            "東京 タワー 12",
            "📡\u{a0}Ridge\r\n",
            "🇺 🇸",
            "-12 v1.2 W7ABC-12",
        ] {
            let doc = tokenize(input, &PinnedSegmenter);
            let rebuilt: String = (0..doc.tokens.len()).map(|t| doc.text(t)).collect();
            assert_eq!(rebuilt, input);
            let mut at = 0;
            for token in &doc.tokens {
                assert_eq!(token.span.start, at);
                assert!(doc.is_boundary(token.span.start));
                at = token.span.end;
            }
            assert_eq!(at, input.len());
        }
    }

    #[test]
    fn identifiers_and_numbers_are_recognized_before_words() {
        use TokenKind::*;
        assert_eq!(
            non_space("Node12 W7ABC-12 v1.2 007 1.2 -12 1/2 Alt"),
            vec![
                (Identifier, "Node12".into()),
                (Identifier, "W7ABC-12".into()),
                (Identifier, "v1.2".into()),
                (Number, "007".into()),
                (Number, "1.2".into()),
                (Number, "-12".into()),
                (Number, "1/2".into()),
                (Word, "Alt".into()),
            ]
        );
    }

    #[test]
    fn words_keep_apostrophes_and_hyphens_but_not_trailing_punctuation() {
        use TokenKind::*;
        assert_eq!(
            non_space("O'Brien Sedro-Woolley Mt. St.Helens Portland,OR"),
            vec![
                (Word, "O'Brien".into()),
                (Word, "Sedro-Woolley".into()),
                (Word, "Mt".into()),
                (Symbol, ".".into()),
                (Word, "St".into()),
                (Symbol, ".".into()),
                (Word, "Helens".into()),
                (Word, "Portland".into()),
                (Symbol, ",".into()),
                (Word, "OR".into()),
            ]
        );
    }

    #[test]
    fn compacted_and_non_ascii_words_stay_whole() {
        use TokenKind::*;
        assert_eq!(
            non_space("CedarCrk Café São東京"),
            vec![
                (Word, "CedarCrk".into()),
                (Opaque, "Café".into()),
                (Opaque, "São東京".into()),
            ]
        );
        // A decomposed accent makes the cluster non-ASCII.
        assert_eq!(non_space("Cafe\u{301}")[0].0, Opaque);
    }

    #[test]
    fn a_space_carrying_a_combining_mark_is_not_whitespace() {
        // U+0301 attaches to the space before it, so that cluster is a
        // symbol that must be preserved, not a removable separator.
        let found = kinds("a \u{301}b");
        assert_eq!(found[1], (TokenKind::Symbol, " \u{301}".to_string()));
    }

    #[test]
    fn a_hyphen_before_digits_is_a_sign_only_after_a_non_alphanumeric() {
        use TokenKind::*;
        assert_eq!(non_space("Rock-12")[0], (Identifier, "Rock-12".into()));
        assert_eq!(non_space("Rpt -12")[1], (Number, "-12".into()));
    }
}
