//! Reduction candidates for each anchor token, and the deltas they produce.

use std::sync::Arc;

use super::dictionary::CompiledDictionary;
use super::fallback;
use super::policy::{CandidateKey, Policy, Tier};
use super::render::{Delta, Doc, Form, State, join_allowed, partner_after, partner_before};
use super::tokenize::TokenKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Replace a whitespace token with `" "` (collapse) or `""` (trim/remove).
    Space {
        token: usize,
        text: &'static str,
    },
    /// Move a match to the next form in its approved chain.
    ApplyForm {
        m: usize,
        level: u8,
    },
    /// Delete a redundant match, with one now-orphaned separator.
    Delete {
        m: usize,
    },
    Mechanical {
        token: usize,
        text: Arc<str>,
    },
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub key: CandidateKey,
    pub action: Action,
}

pub struct Inputs<'a> {
    pub doc: &'a Doc,
    pub dictionary: &'a CompiledDictionary,
    pub policy: &'a Policy,
}

/// Whether the fallback may shorten this word at all.
pub fn mechanically_eligible(doc: &Doc, token: usize) -> bool {
    let protection = &doc.protection[token];
    doc.kind(token) == TokenKind::Word
        && doc.tokens.tokens[token].graphemes > 3
        && doc
            .tokens
            .text(token)
            .bytes()
            .all(|b| b.is_ascii_alphabetic())
        && !(protection.no_mechanical
            || protection.exact
            || protection.direction
            || protection.user)
        && doc.token_match[token].is_none()
}

/// Builds the ordering key for a candidate. The saving is negated so that, with the key's
/// ascending order, a bigger saving sorts first within a tier and priority; source position
/// and rule id then make the order total and deterministic.
fn key(
    tier: Tier,
    priority: i64,
    saving: usize,
    start: usize,
    rule: &str,
    anchor: usize,
) -> CandidateKey {
    CandidateKey {
        tier,
        priority,
        neg_saving: -(saving as i64),
        source_start: start,
        rule_id: Arc::from(rule),
        anchor,
    }
}

/// The separator a deletion takes with it: the following one if present,
/// otherwise the preceding one.
pub fn delete_separator(doc: &Doc, state: &State, m: usize) -> Option<usize> {
    let found = &doc.matches[m];
    let space = |t: usize| doc.kind(t) == TokenKind::Space && !state.is_empty(t);
    let after = found.last + 1;
    if after < state.forms.len() && space(after) {
        return Some(after);
    }
    found.first.checked_sub(1).filter(|&before| space(before))
}

/// Every candidate owned by `anchor` in the current state. A whitespace token owns its
/// collapse/trim/removal; the first token of a dictionary match owns that match's next form and
/// its deletion; a word owns its mechanical shortening. Candidates that would not shorten the
/// label are not produced.
pub fn for_anchor(inputs: &Inputs, state: &State, anchor: usize) -> Vec<Candidate> {
    let doc = inputs.doc;
    let start = doc.tokens.tokens[anchor].span.start;
    let mut found = Vec::new();

    if doc.kind(anchor) == TokenKind::Space
        && !doc.protection[anchor].user
        && !state.is_empty(anchor)
    {
        let graphemes = state.graphemes[anchor] as usize;
        let left = partner_before(doc, state, anchor);
        let right = partner_after(doc, state, anchor);
        let (tier, rule, text, saving) = match (left, right) {
            (Some(left), Some(right)) => {
                if graphemes >= 2 {
                    (Tier::Whitespace, "ws.collapse", " ", graphemes - 1)
                } else if join_allowed(
                    doc,
                    left,
                    state.text(doc, left),
                    right,
                    state.text(doc, right),
                ) {
                    (Tier::SpaceRemoval, "ws.remove", "", 1)
                } else {
                    return found;
                }
            }
            _ => (Tier::Whitespace, "ws.trim", "", graphemes),
        };
        found.push(Candidate {
            key: key(tier, 0, saving, start, rule, anchor),
            action: Action::Space {
                token: anchor,
                text,
            },
        });
        return found;
    }

    if let Some(m) = doc.token_match[anchor].filter(|&m| doc.matches[m].first == anchor)
        && !state.deleted[m]
    {
        let found_match = &doc.matches[m];
        let entry = &inputs.dictionary.entries[found_match.entry];
        let current: usize = state.graphemes[found_match.first..=found_match.last]
            .iter()
            .map(|&g| g as usize)
            .sum();
        let next = state.level[m].map_or(0, |level| usize::from(level) + 1);
        if next < entry.forms.len()
            && let Some(saving) = current
                .checked_sub(entry.form_graphemes[next])
                .filter(|&s| s > 0)
        {
            found.push(Candidate {
                key: key(
                    Tier::from_dictionary(entry.tier),
                    i64::from(entry.priority),
                    saving,
                    start,
                    &format!("{}#{next}", entry.id),
                    anchor,
                ),
                action: Action::ApplyForm {
                    m,
                    level: next as u8,
                },
            });
        }
        let redundant = entry
            .removable_when
            .iter()
            .any(|tag| doc.context.redundant_tags.contains(tag));
        let representable = doc.protection[found_match.first..=found_match.last]
            .iter()
            .all(|p| !p.must_represent);
        if redundant && representable {
            let separator =
                delete_separator(doc, state, m).map_or(0, |token| state.graphemes[token] as usize);
            found.push(Candidate {
                key: key(
                    Tier::Redundant,
                    i64::from(entry.priority),
                    current + separator,
                    start,
                    &format!("{}#delete", entry.id),
                    anchor,
                ),
                action: Action::Delete { m },
            });
        }
    }

    if mechanically_eligible(doc, anchor)
        && let Some((text, rule)) =
            fallback::next_step(state.text(doc, anchor), inputs.policy.fallback)
    {
        let length = state.graphemes[anchor] as i64;
        found.push(Candidate {
            // Longer words go first (priority is ascending); the saving is a nominal 1 grapheme.
            key: key(Tier::Mechanical, -length, 1, start, rule, anchor),
            action: Action::Mechanical {
                token: anchor,
                text: Arc::from(text),
            },
        });
    }
    found
}

fn empty() -> Form {
    Form::Text(Arc::from(""))
}

/// The changes an action makes, or `None` if it would remove every
/// non-space token of a non-empty label.
pub fn delta(inputs: &Inputs, state: &State, action: &Action) -> Option<Delta> {
    let doc = inputs.doc;
    Some(match action {
        Action::Space { token, text } => Delta {
            forms: vec![(*token, Form::Text(Arc::from(*text)), text.len() as u32)],
            level: None,
            deleted: None,
        },
        Action::ApplyForm { m, level } => {
            let found = &doc.matches[*m];
            let entry = &inputs.dictionary.entries[found.entry];
            let index = usize::from(*level);
            let mut forms = vec![(
                found.first,
                Form::Text(Arc::from(entry.forms[index].as_str())),
                entry.form_graphemes[index] as u32,
            )];
            forms.extend((found.first + 1..=found.last).map(|t| (t, empty(), 0)));
            Delta {
                forms,
                level: Some((*m, Some(*level))),
                deleted: None,
            }
        }
        Action::Delete { m } => {
            let found = &doc.matches[*m];
            let survivor = (0..state.forms.len()).any(|t| {
                !(found.first..=found.last).contains(&t)
                    && !state.is_empty(t)
                    && doc.kind(t) != TokenKind::Space
            });
            if !survivor {
                return None;
            }
            let mut forms: Vec<_> = (found.first..=found.last)
                .map(|t| (t, empty(), 0))
                .collect();
            if let Some(separator) = delete_separator(doc, state, *m) {
                forms.push((separator, empty(), 0));
            }
            Delta {
                forms,
                level: None,
                deleted: Some(*m),
            }
        }
        Action::Mechanical { token, text } => Delta {
            forms: vec![(*token, Form::Text(text.clone()), text.len() as u32)],
            level: None,
            deleted: None,
        },
    })
}

/// Why a rule fired, for the trace.
pub fn reason(action: &Action, rule: &str) -> &'static str {
    match action {
        Action::Space { .. } if rule == "ws.trim" => "trimmed outer whitespace",
        Action::Space { .. } if rule == "ws.collapse" => "collapsed a whitespace run",
        Action::Space { .. } => "removed a safe separator",
        Action::ApplyForm { .. } => "applied the next approved form",
        Action::Delete { .. } => "deleted a word the application declared redundant",
        Action::Mechanical { .. } if rule == "mechanical.vowel" => "dropped an internal vowel",
        Action::Mechanical { .. } => "clipped the final letter",
    }
}
