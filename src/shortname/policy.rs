//! Reduction tiers, fallback modes, and the fixed candidate ordering.

use std::fmt;
use std::sync::Arc;

/// Bumped whenever an intentional change alters output for some input.
pub const POLICY_VERSION: &str = "1";

/// Reduction tiers, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    /// 1a: trim outer ASCII whitespace; collapse an internal run to one space.
    Whitespace,
    /// 1b: remove a single internal space where the join is safe.
    SpaceRemoval,
    /// 2: conventional feature, street, direction, radio, and state forms.
    Conventional,
    /// 3: context-qualified regional place aliases.
    Regional,
    /// 4: whole words the application declared redundant.
    Redundant,
    /// 5: opt-in mechanical shortening.
    Mechanical,
}

impl Tier {
    /// Maps an entry's declared tier number: 3 and above is regional, anything lower conventional.
    pub fn from_dictionary(tier: u8) -> Self {
        if tier >= 3 {
            Self::Regional
        } else {
            Self::Conventional
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Whitespace => "1a",
            Self::SpaceRemoval => "1b",
            Self::Conventional => "2",
            Self::Regional => "3",
            Self::Redundant => "4",
            Self::Mechanical => "5",
        })
    }
}

/// What to do once every approved rule is used up.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum FallbackMode {
    /// Stop and report that the label does not fit.
    #[default]
    Off,
    /// Clip the longest ordinary word by its last letter, down to three.
    Prefix,
    /// Drop the rightmost internal vowel of the longest ordinary word, then
    /// clip, down to three letters.
    InternalVowelsThenPrefix,
}

impl FallbackMode {
    pub fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Prefix => "prefix",
            Self::InternalVowelsThenPrefix => "internal-vowels-then-prefix",
        }
    }
}

/// Behavior switches that change output. Anything added here must bump `POLICY_VERSION`
/// (via the profile id) when its default alters results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub fallback: FallbackMode,
    /// Lookup keys of words preserved exactly wherever they stand alone.
    pub exact_words: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            fallback: FallbackMode::Off,
            exact_words: vec!["alt".to_string()],
        }
    }
}

/// The stable ordering tuple: lower wins. The requested limit is not part of
/// it, which is what makes every limit a prefix of one path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CandidateKey {
    pub tier: Tier,
    pub priority: i64,
    /// Negated grapheme saving, so a bigger saving sorts first.
    pub neg_saving: i64,
    pub source_start: usize,
    /// Compared as bytes (ASCII order), never by locale.
    pub rule_id: Arc<str>,
    /// Token that owns the candidate; makes keys unique.
    pub anchor: usize,
}
