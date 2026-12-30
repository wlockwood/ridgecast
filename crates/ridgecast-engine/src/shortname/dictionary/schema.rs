//! Dictionary pack and source-register schema, with strict validation.
//!
//! Packs are data only: a `match` is a sequence of normalized tokens and a
//! `form` is a literal replacement. Nothing in a pack is executed or
//! interpreted as a pattern.

use serde::{Deserialize, Serialize};

use super::super::error::{PackValidationError, ValidationReason};
use super::super::unicode::{GraphemeAdapter, lookup_key};

pub const SCHEMA_VERSION: u32 = 1;
/// Longest accepted phrase, in lexical tokens.
pub const MAX_PHRASE_TOKENS: usize = 8;
/// Longest accepted chain of forms.
pub const MAX_CHAIN_FORMS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DictionaryPack {
    pub id: String,
    pub version: String,
    pub schema_version: u32,
    pub language: String,
    #[serde(default)]
    pub description: String,
    pub source_refs: Vec<String>,
    pub entries: Vec<DictionaryEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryKind {
    /// A geographic feature word (Mountain, Creek).
    Feature,
    /// A street-type word (Road, Highway).
    Street,
    /// A compass direction. Must stay represented; never mechanically edited.
    Direction,
    /// A radio or facility convention (Repeater, Tower).
    Radio,
    /// A state, district, or possession name.
    Admin,
    /// A specific place alias (Olympia).
    Place,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryStatus {
    Approved,
    Candidate,
    Blocked,
}

/// Context an entry needs. Every declared field must be satisfied by the
/// caller's context; an absent context field never counts as a match.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Requirements {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin1: Option<String>,
    /// The phrase must be covered exactly by a caller entity span of this
    /// kind (for example `admin1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
}

impl Requirements {
    /// How many fields are declared; more specific entries win ties.
    pub fn specificity(&self) -> u8 {
        [
            &self.language,
            &self.country,
            &self.admin1,
            &self.entity_kind,
            &self.entity_id,
        ]
        .iter()
        .filter(|field| field.is_some())
        .count() as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DictionaryEntry {
    pub id: String,
    /// Normalized lexical tokens (NFC, ASCII lowercase), not a pattern.
    #[serde(rename = "match")]
    pub match_tokens: Vec<String>,
    /// Successively shorter compact replacements, in canonical casing.
    pub forms: Vec<String>,
    pub kind: EntryKind,
    /// 2 is a conventional form, 3 a regional alias; unused for `exact` entries.
    pub tier: u8,
    /// Lower sorts first among candidates in the same tier.
    pub priority: i32,
    #[serde(default)]
    pub requires: Requirements,
    pub must_represent: bool,
    pub allow_mechanical: bool,
    /// Preserve the matched words exactly instead of replacing them.
    #[serde(default)]
    pub exact: bool,
    /// Application context tags that allow deleting the unit outright.
    #[serde(default)]
    pub removable_when: Vec<String>,
    /// Display name, used where an entry names a region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub source_refs: Vec<String>,
    pub status: EntryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SourceRegister {
    pub schema_version: u32,
    pub sources: Vec<SourceRecord>,
}

/// Provenance for dictionary entries. Linguistic approval (is the form a good
/// abbreviation?) and redistribution approval (may we ship it?) are recorded
/// separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SourceRecord {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieved: Option<String>,
    pub license: String,
    pub redistribution: String,
    pub linguistic_approval: String,
    #[serde(default)]
    pub notes: String,
}

impl SourceRegister {
    /// Parses a source register; errs on malformed JSON, unknown fields, or a schema mismatch.
    pub fn parse(json: &str) -> Result<Self, PackValidationError> {
        let register: Self = serde_json::from_str(json).map_err(|error| PackValidationError {
            pack_id: "sources".into(),
            entry_id: None,
            reason: ValidationReason::Parse(error.to_string()),
        })?;
        if register.schema_version != SCHEMA_VERSION {
            return Err(PackValidationError {
                pack_id: "sources".into(),
                entry_id: None,
                reason: ValidationReason::UnsupportedSchema(register.schema_version),
            });
        }
        Ok(register)
    }

    fn knows(&self, id: &str) -> bool {
        self.sources.iter().any(|source| source.id == id)
    }
}

/// Parses and validates a runtime pack. Only approved entries are accepted:
/// candidate records belong in research archives, not in shipped packs.
pub fn validate_pack(
    json: &str,
    sources: &SourceRegister,
    adapter: &dyn GraphemeAdapter,
) -> Result<DictionaryPack, PackValidationError> {
    let pack: DictionaryPack = serde_json::from_str(json).map_err(|error| PackValidationError {
        pack_id: pack_id_hint(json),
        entry_id: None,
        reason: ValidationReason::Parse(error.to_string()),
    })?;
    let pack_error = |reason| PackValidationError {
        pack_id: pack.id.clone(),
        entry_id: None,
        reason,
    };
    if pack.schema_version != SCHEMA_VERSION {
        return Err(pack_error(ValidationReason::UnsupportedSchema(
            pack.schema_version,
        )));
    }
    if pack.source_refs.is_empty() {
        return Err(pack_error(ValidationReason::MissingProvenance));
    }
    if let Some(unknown) = pack.source_refs.iter().find(|id| !sources.knows(id)) {
        return Err(pack_error(ValidationReason::UnknownSource(unknown.clone())));
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in &pack.entries {
        if !seen.insert(entry.id.as_str()) {
            return Err(PackValidationError {
                pack_id: pack.id.clone(),
                entry_id: Some(entry.id.clone()),
                reason: ValidationReason::DuplicateId,
            });
        }
        validate_entry(entry, sources, adapter).map_err(|reason| PackValidationError {
            pack_id: pack.id.clone(),
            entry_id: Some(entry.id.clone()),
            reason,
        })?;
    }
    Ok(pack)
}

/// Best-effort pack ID for a parse error, so the diagnostic names the file.
fn pack_id_hint(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|value| value.get("id")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "<unparsed>".into())
}

/// Checks one entry in isolation; cross-entry conflicts are found when packs
/// are compiled together.
pub fn validate_entry(
    entry: &DictionaryEntry,
    sources: &SourceRegister,
    adapter: &dyn GraphemeAdapter,
) -> Result<(), ValidationReason> {
    use ValidationReason as R;
    if entry.status != EntryStatus::Approved {
        return Err(R::NotApproved);
    }
    if entry.source_refs.is_empty() {
        return Err(R::MissingProvenance);
    }
    if let Some(unknown) = entry.source_refs.iter().find(|id| !sources.knows(id)) {
        return Err(R::UnknownSource(unknown.clone()));
    }
    if entry.match_tokens.is_empty() {
        return Err(R::EmptyMatch);
    }
    if entry.match_tokens.len() > MAX_PHRASE_TOKENS {
        return Err(R::PhraseTooLong);
    }
    for token in &entry.match_tokens {
        if token.is_empty() || token.chars().any(char::is_whitespace) || lookup_key(token) != *token
        {
            return Err(R::MatchNotNormalized(token.clone()));
        }
    }
    if entry.requires.entity_id.is_some() && entry.requires.entity_kind.is_none() {
        return Err(R::EntityIdWithoutKind);
    }
    for tag in &entry.removable_when {
        let valid = tag
            .split_once(':')
            .is_some_and(|(namespace, value)| !namespace.is_empty() && !value.is_empty());
        if !valid || tag.chars().any(char::is_whitespace) {
            return Err(R::InvalidTag(tag.clone()));
        }
    }
    if entry.must_represent && !entry.removable_when.is_empty() {
        return Err(R::Contradictory("mustRepresent with removableWhen"));
    }
    if entry.kind == EntryKind::Direction && (!entry.must_represent || entry.allow_mechanical) {
        return Err(R::Contradictory(
            "directions must stay represented and never be edited mechanically",
        ));
    }

    if entry.exact {
        if !entry.forms.is_empty() {
            return Err(R::Contradictory("exact with replacement forms"));
        }
        if !entry.removable_when.is_empty() || entry.allow_mechanical {
            return Err(R::Contradictory("exact with deletion or mechanical edits"));
        }
        return Ok(());
    }

    if !matches!(entry.tier, 2 | 3) {
        return Err(R::InvalidTier(entry.tier));
    }
    if entry.forms.is_empty() {
        return Err(R::EmptyForms);
    }
    if entry.forms.len() > MAX_CHAIN_FORMS {
        return Err(R::ChainTooLong);
    }
    // The first form must beat the matched words joined without separators, the length the
    // label would have after safe space removal; the spaced length would be too lenient.
    let mut previous = adapter.count(&entry.match_tokens.concat());
    for (index, form) in entry.forms.iter().enumerate() {
        // Whitespace would reintroduce separators; digits could manufacture a
        // new identifier next to a number.
        if form.is_empty()
            || form
                .chars()
                .any(|c| c.is_whitespace() || c.is_ascii_digit() || c.is_control())
        {
            return Err(R::InvalidForm(form.clone()));
        }
        let length = adapter.count(form);
        if length >= previous {
            return Err(if index == 0 {
                R::FormDoesNotShorten(form.clone())
            } else {
                R::NonDecreasingChain(form.clone())
            });
        }
        previous = length;
    }
    Ok(())
}
