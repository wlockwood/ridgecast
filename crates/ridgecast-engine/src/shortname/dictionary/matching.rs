//! Context-qualified token and phrase matching against the original tokens.

use std::ops::Range;

use super::super::protect::Protection;
use super::super::tokenize::{TokenDocument, TokenKind};
use super::super::unicode::lookup_key;
use super::compile::CompiledDictionary;
use super::schema::{EntryKind, Requirements};

/// What the caller knows about a label. Nothing here is guessed: an absent
/// field means unknown, and entries that need it do not apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Context {
    pub language: Option<String>,
    pub country: Option<String>,
    /// First-level subdivision code within `country`, such as `WA`.
    pub admin1: Option<String>,
    /// Spans the caller has identified as named entities.
    pub entities: Vec<EntitySpan>,
    /// Application tags that make specific words redundant, such as
    /// `device-type:repeater`. Never inferred from the label itself.
    pub redundant_tags: Vec<String>,
}

/// A caller-identified entity, in UTF-8 byte offsets of the input.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntitySpan {
    pub span: Range<usize>,
    /// For example `admin1`.
    pub kind: String,
    /// For example `US-NC`.
    pub id: Option<String>,
}

/// A selected dictionary match: tokens `first..=last` form one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub entry: usize,
    pub first: usize,
    pub last: usize,
    /// `Some(level)` when the input already uses `forms[level]`; the chain
    /// continues from there instead of re-matching the original word.
    pub start_level: Option<u8>,
}

/// A required field is met only by an equal (ASCII case-insensitive) actual value; an unknown
/// actual never satisfies a requirement.
fn same(required: &Option<String>, actual: &Option<String>) -> bool {
    match required {
        None => true,
        Some(required) => actual
            .as_deref()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(required)),
    }
}

/// Whether the caller's context satisfies every declared requirement for a phrase covering
/// `span` (UTF-8 byte offsets); entity requirements need an entity covering exactly that span.
pub fn requirements_met(requires: &Requirements, context: &Context, span: &Range<usize>) -> bool {
    same(&requires.language, &context.language)
        && same(&requires.country, &context.country)
        && same(&requires.admin1, &context.admin1)
        && requires.entity_kind.as_ref().is_none_or(|kind| {
            context.entities.iter().any(|entity| {
                entity.span == *span
                    && entity.kind.eq_ignore_ascii_case(kind)
                    && same(&requires.entity_id, &entity.id)
            })
        })
}

/// Whether a token may take part in a match: a plain word, or digit-free opaque text, that is
/// not already exact-protected.
fn lexical(document: &TokenDocument, protection: &[Protection], token: usize) -> bool {
    let info = &document.tokens[token];
    let kind_ok = match info.kind {
        TokenKind::Word => true,
        TokenKind::Opaque => !info.has_digit,
        _ => false,
    };
    kind_ok && !protection[token].exact
}

/// Selects non-overlapping matches and records the protection they imply.
///
/// Precedence: exact-preservation entries, then longer phrases, then more
/// specific context, then source position, then entry ID. Matches are taken
/// against the original tokens and may only span single whitespace runs,
/// never punctuation.
pub fn match_document(
    document: &TokenDocument,
    protection: &mut [Protection],
    dictionary: &CompiledDictionary,
    context: &Context,
) -> Vec<Match> {
    let tokens = &document.tokens;
    let mut found = Vec::new();
    for start in 0..tokens.len() {
        if !lexical(document, protection, start) {
            continue;
        }
        let mut node = &dictionary.trie;
        let mut at = start;
        let mut words = 0;
        while let Some(next) = node.children.get(&lookup_key(document.text(at))) {
            node = next;
            words += 1;
            let span = tokens[start].span.start..tokens[at].span.end;
            for &entry in &node.entries {
                if requirements_met(&dictionary.entries[entry].requires, context, &span) {
                    found.push((entry, start, at, words));
                }
            }
            let continues = at + 2 < tokens.len()
                && tokens[at + 1].kind == TokenKind::Space
                && !protection[at + 1].user
                && lexical(document, protection, at + 2);
            if !continues {
                break;
            }
            at += 2;
        }
    }

    found.sort_by(|a, b| {
        let (ea, eb) = (&dictionary.entries[a.0], &dictionary.entries[b.0]);
        eb.exact
            .cmp(&ea.exact)
            .then(b.3.cmp(&a.3))
            .then(eb.requires.specificity().cmp(&ea.requires.specificity()))
            .then(a.1.cmp(&b.1))
            .then(ea.id.cmp(&eb.id))
    });
    let mut taken = vec![false; tokens.len()];
    let mut matches = Vec::new();
    for (entry, first, last, _) in found {
        if taken[first..=last].iter().any(|&t| t) {
            continue;
        }
        taken[first..=last].iter_mut().for_each(|t| *t = true);
        let compiled = &dictionary.entries[entry];
        for flags in &mut protection[first..=last] {
            if compiled.exact {
                flags.exact = true;
            }
            flags.no_mechanical |= !compiled.allow_mechanical || compiled.exact;
            flags.must_represent |= compiled.must_represent || compiled.exact;
            flags.direction |= compiled.kind == EntryKind::Direction;
        }
        if !compiled.exact {
            matches.push(Match {
                entry,
                first,
                last,
                start_level: None,
            });
        }
    }

    // Already-abbreviated words: never expand them, never mangle them, and
    // continue an approved chain only where the entry applies here. When several
    // entries share a form, the most specific wins, then the lowest ID.
    for token in 0..tokens.len() {
        if taken[token] || !lexical(document, protection, token) {
            continue;
        }
        let Some(known) = dictionary
            .known_forms
            .get(&lookup_key(document.text(token)))
        else {
            continue;
        };
        protection[token].no_mechanical = true;
        if known
            .iter()
            .any(|form| dictionary.entries[form.entry].kind == EntryKind::Direction)
        {
            protection[token].direction = true;
            protection[token].must_represent = true;
        }
        let span = tokens[token].span.clone();
        let continuation = known
            .iter()
            .filter(|form| {
                let entry = &dictionary.entries[form.entry];
                usize::from(form.level) + 1 < entry.forms.len()
                    && requirements_met(&entry.requires, context, &span)
            })
            .max_by(|a, b| {
                let (ea, eb) = (&dictionary.entries[a.entry], &dictionary.entries[b.entry]);
                ea.requires
                    .specificity()
                    .cmp(&eb.requires.specificity())
                    .then(eb.id.cmp(&ea.id))
            });
        if let Some(form) = continuation {
            matches.push(Match {
                entry: form.entry,
                first: token,
                last: token,
                start_level: Some(form.level),
            });
        }
    }
    matches.sort_by_key(|m| m.first);
    matches
}
