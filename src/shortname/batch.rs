//! Shortening many labels at once and reporting collisions.
//!
//! Collisions are reported, never repaired: no suffixes or hashes are added,
//! and a short form is never used as an identity.

use std::collections::{BTreeMap, BTreeSet};

use super::engine::{PrepareOptions, ShortenResult, Shortener};
use super::error::ShortenError;
use super::unicode::lookup_key;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedInput {
    /// Caller-supplied stable ID; must be unique within the batch.
    pub id: String,
    pub input: String,
    pub options: PrepareOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Comparison {
    /// Byte-identical output.
    Exact,
    /// Equal after NFC and ASCII case folding, but not byte-identical.
    Folded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionKind {
    /// Every member had the same original label.
    DuplicateInput,
    /// Different originals produced the same short form.
    DistinctInputCollision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collision {
    /// The shared short form; for `Folded` collisions, its `lookup_key` (folded) form.
    pub output_key: String,
    pub comparison: Comparison,
    /// Sorted member IDs.
    pub member_ids: Vec<String>,
    pub kind: CollisionKind,
}

#[derive(Debug)]
pub struct BatchResult {
    /// One entry per input, keyed by its `NamedInput::id`.
    pub results: BTreeMap<String, Result<ShortenResult, ShortenError>>,
    /// Sorted by output key, exact before folded.
    pub collisions: Vec<Collision>,
}

impl Shortener {
    /// Shortens each item with the ordinary per-label policy, then reports
    /// labels whose fitted outputs collide. Items that did not fit have no
    /// output and take no part in collisions.
    pub fn shorten_all(
        &self,
        items: &[NamedInput],
        max_graphemes: usize,
    ) -> Result<BatchResult, ShortenError> {
        let mut seen = BTreeSet::new();
        if let Some(duplicate) = items.iter().find(|item| !seen.insert(item.id.as_str())) {
            return Err(ShortenError::DuplicateId(duplicate.id.clone()));
        }

        let mut results = BTreeMap::new();
        let mut exact: BTreeMap<String, Vec<&NamedInput>> = BTreeMap::new();
        for item in items {
            let result = self.shorten(&item.input, max_graphemes, &item.options);
            if let Ok(fitted) = &result
                && let Some(text) = fitted.text()
            {
                exact.entry(text.to_string()).or_default().push(item);
            }
            results.insert(item.id.clone(), result);
        }

        let classify = |members: &[&NamedInput]| {
            if members.iter().all(|m| m.input == members[0].input) {
                CollisionKind::DuplicateInput
            } else {
                CollisionKind::DistinctInputCollision
            }
        };
        let ids = |members: &[&NamedInput]| {
            let mut ids: Vec<String> = members.iter().map(|m| m.id.clone()).collect();
            ids.sort();
            ids
        };

        let mut collisions = Vec::new();
        let mut folded: BTreeMap<String, Vec<(&String, &Vec<&NamedInput>)>> = BTreeMap::new();
        for (text, members) in &exact {
            if members.len() > 1 {
                collisions.push(Collision {
                    output_key: text.clone(),
                    comparison: Comparison::Exact,
                    member_ids: ids(members),
                    kind: classify(members),
                });
            }
            folded
                .entry(lookup_key(text))
                .or_default()
                .push((text, members));
        }
        // Report a folded group only when it joins different exact outputs;
        // otherwise it repeats an exact collision.
        for (key, groups) in folded {
            if groups.len() > 1 {
                let members: Vec<&NamedInput> =
                    groups.iter().flat_map(|(_, m)| m.iter().copied()).collect();
                collisions.push(Collision {
                    output_key: key,
                    comparison: Comparison::Folded,
                    member_ids: ids(&members),
                    kind: classify(&members),
                });
            }
        }
        collisions.sort_by(|a, b| {
            a.output_key
                .cmp(&b.output_key)
                .then(a.comparison.cmp(&b.comparison))
        });
        Ok(BatchResult {
            results,
            collisions,
        })
    }
}
