//! Typed input and configuration errors.

use std::fmt;

/// Why a label could not be prepared for shortening.
///
/// Every variant is a caller or data problem, never a "could not fit" outcome:
/// that is [`super::ShortenResult::NoFit`], which is a normal result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortenError {
    /// The input exceeds the resource guard, measured in UTF-16 code units so
    /// the bound matches the original contract. The input is rejected rather
    /// than truncated.
    InputTooLong { utf16_units: usize, limit: usize },
    /// A caller-supplied protected or entity span is empty, out of range, cuts
    /// a grapheme cluster, or overlaps another span.
    InvalidSpan {
        start: usize,
        end: usize,
        reason: &'static str,
    },
    /// Two batch items share an ID.
    DuplicateId(String),
}

impl fmt::Display for ShortenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLong { utf16_units, limit } => write!(
                f,
                "label is {utf16_units} UTF-16 code units long; the limit is {limit}"
            ),
            Self::InvalidSpan { start, end, reason } => {
                write!(f, "span {start}..{end} is invalid: {reason}")
            }
            Self::DuplicateId(id) => write!(f, "batch item ID {id:?} is used more than once"),
        }
    }
}

impl std::error::Error for ShortenError {}

/// What is wrong with a dictionary pack, entry, or override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationReason {
    Parse(String),
    UnsupportedSchema(u32),
    DuplicateId,
    NotApproved,
    MissingProvenance,
    UnknownSource(String),
    EmptyMatch,
    MatchNotNormalized(String),
    PhraseTooLong,
    EmptyForms,
    InvalidForm(String),
    FormDoesNotShorten(String),
    NonDecreasingChain(String),
    ChainTooLong,
    InvalidTier(u8),
    InvalidTag(String),
    EntityIdWithoutKind,
    Contradictory(&'static str),
    ConflictsWith(String),
    UnknownOverride,
}

/// A rejected dictionary pack or entry, with a deterministic diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackValidationError {
    pub pack_id: String,
    pub entry_id: Option<String>,
    pub reason: ValidationReason,
}

impl fmt::Display for PackValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pack {:?}", self.pack_id)?;
        if let Some(entry) = &self.entry_id {
            write!(f, ", entry {entry:?}")?;
        }
        write!(f, ": {:?}", self.reason)
    }
}

impl std::error::Error for PackValidationError {}
