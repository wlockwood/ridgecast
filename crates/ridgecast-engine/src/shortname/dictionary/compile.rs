//! Merges validated packs into one immutable, order-independent dictionary.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::super::error::{PackValidationError, ValidationReason};
use super::super::unicode::{GraphemeAdapter, lookup_key};
use super::schema::{
    DictionaryEntry, DictionaryPack, EntryKind, Requirements, SourceRegister, validate_entry,
};

/// Caller changes applied by entry ID, so they never depend on load order.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    /// Entry IDs to remove.
    pub disable: Vec<String>,
    /// Entries that replace the existing entry with the same ID.
    pub replace: Vec<DictionaryEntry>,
}

/// A validated entry plus per-form grapheme counts. Its serialized form (without
/// `form_graphemes`, which is derived) is what the manifest checksum covers.
#[derive(Debug, Clone, Serialize)]
pub struct CompiledEntry {
    pub id: String,
    pub match_tokens: Vec<String>,
    pub forms: Vec<String>,
    #[serde(skip)]
    pub form_graphemes: Vec<usize>,
    pub kind: EntryKind,
    pub tier: u8,
    pub priority: i32,
    pub requires: Requirements,
    pub must_represent: bool,
    pub allow_mechanical: bool,
    pub exact: bool,
    pub removable_when: Vec<String>,
    pub label: Option<String>,
}

/// Prefix tree over entries' `match_tokens` (lookup keys), used to find multi-word matches.
#[derive(Debug, Default)]
pub struct TrieNode {
    pub children: HashMap<String, TrieNode>,
    /// Entries whose match ends here, as indices into `entries`.
    pub entries: Vec<usize>,
}

/// One known abbreviated form: entry index and position in its chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownForm {
    pub entry: usize,
    pub level: u8,
}

#[derive(Debug)]
pub struct CompiledDictionary {
    /// Sorted by ID, so indices are stable regardless of pack order.
    pub entries: Vec<CompiledEntry>,
    pub trie: TrieNode,
    /// Lookup key of every form, for recognizing already-abbreviated input.
    pub known_forms: HashMap<String, Vec<KnownForm>>,
    pub manifest: BuildManifest,
}

/// What went into a compiled dictionary; enough to tell whether two builds
/// can produce different output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildManifest {
    pub schema_version: u32,
    /// (pack ID, version), sorted by ID.
    pub packs: Vec<(String, String)>,
    /// SHA-256 of the canonical compiled entries.
    pub checksum: String,
    /// Source IDs cited by at least one compiled entry or pack, sorted.
    pub sources: Vec<String>,
}

/// Validates the packs together, applies overrides, and builds the indexes.
/// Errs on duplicate pack or entry IDs, invalid entries, overrides naming unknown entries, or
/// two entries with the same words and requirements but different forms. Output is independent
/// of pack order.
pub fn compile_packs(
    packs: &[DictionaryPack],
    overrides: &Overrides,
    sources: &SourceRegister,
    adapter: &dyn GraphemeAdapter,
) -> Result<CompiledDictionary, PackValidationError> {
    let error = |pack_id: &str, entry_id: &str, reason| PackValidationError {
        pack_id: pack_id.to_string(),
        entry_id: Some(entry_id.to_string()),
        reason,
    };

    let mut pack_ids = BTreeSet::new();
    let mut by_id: BTreeMap<String, (String, DictionaryEntry)> = BTreeMap::new();
    let mut cited = BTreeSet::new();
    for pack in packs {
        if !pack_ids.insert(pack.id.clone()) {
            return Err(PackValidationError {
                pack_id: pack.id.clone(),
                entry_id: None,
                reason: ValidationReason::DuplicateId,
            });
        }
        cited.extend(pack.source_refs.iter().cloned());
        for entry in &pack.entries {
            // Packs built in code skip `validate_pack`, so check them here too.
            validate_entry(entry, sources, adapter)
                .map_err(|reason| error(&pack.id, &entry.id, reason))?;
            if by_id
                .insert(entry.id.clone(), (pack.id.clone(), entry.clone()))
                .is_some()
            {
                return Err(error(&pack.id, &entry.id, ValidationReason::DuplicateId));
            }
        }
    }

    for id in &overrides.disable {
        if by_id.remove(id).is_none() {
            return Err(error("overrides", id, ValidationReason::UnknownOverride));
        }
    }
    for entry in &overrides.replace {
        if !by_id.contains_key(&entry.id) {
            return Err(error(
                "overrides",
                &entry.id,
                ValidationReason::UnknownOverride,
            ));
        }
        validate_entry(entry, sources, adapter)
            .map_err(|reason| error("overrides", &entry.id, reason))?;
        by_id.insert(entry.id.clone(), ("overrides".into(), entry.clone()));
    }

    // Same words under the same requirements must agree. Different
    // requirements are not a conflict: at most one can apply to a context
    // with that specificity, and specificity orders the rest.
    let mut seen: BTreeMap<(Vec<String>, Requirements), &str> = BTreeMap::new();
    for (pack_id, entry) in by_id.values() {
        let key = (entry.match_tokens.clone(), entry.requires.clone());
        if let Some(other) = seen.insert(key, &entry.id) {
            let (_, earlier) = &by_id[other];
            if earlier.forms != entry.forms || earlier.exact != entry.exact {
                return Err(error(
                    pack_id,
                    &entry.id,
                    ValidationReason::ConflictsWith(other.to_string()),
                ));
            }
        }
    }

    let entries: Vec<CompiledEntry> = by_id
        .into_values()
        .map(|(_, entry)| {
            cited.extend(entry.source_refs.iter().cloned());
            CompiledEntry {
                form_graphemes: entry.forms.iter().map(|f| adapter.count(f)).collect(),
                id: entry.id,
                match_tokens: entry.match_tokens,
                forms: entry.forms,
                kind: entry.kind,
                tier: entry.tier,
                priority: entry.priority,
                requires: entry.requires,
                must_represent: entry.must_represent,
                allow_mechanical: entry.allow_mechanical,
                exact: entry.exact,
                removable_when: entry.removable_when,
                label: entry.label,
            }
        })
        .collect();

    let mut trie = TrieNode::default();
    let mut known_forms: HashMap<String, Vec<KnownForm>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let mut node = &mut trie;
        for token in &entry.match_tokens {
            node = node.children.entry(token.clone()).or_default();
        }
        node.entries.push(index);
        for (level, form) in entry.forms.iter().enumerate() {
            known_forms
                .entry(lookup_key(form))
                .or_default()
                .push(KnownForm {
                    entry: index,
                    level: level as u8,
                });
        }
    }

    let canonical = serde_json::to_vec(&entries).expect("compiled entries serialize");
    let checksum = Sha256::digest(&canonical)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let manifest = BuildManifest {
        schema_version: super::schema::SCHEMA_VERSION,
        packs: {
            let mut list: Vec<_> = packs
                .iter()
                .map(|pack| (pack.id.clone(), pack.version.clone()))
                .collect();
            list.sort();
            list
        },
        checksum,
        sources: cited.into_iter().collect(),
    };

    Ok(CompiledDictionary {
        entries,
        trie,
        known_forms,
        manifest,
    })
}
