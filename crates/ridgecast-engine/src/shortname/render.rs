//! Path state, rendering, join safety, and transition validation.
//!
//! The state keeps every original token and records only its current form,
//! so source identity, order, and spans survive every step.

use std::sync::Arc;

use super::dictionary::Context;
use super::dictionary::matching::Match;
use super::protect::Protection;
use super::tokenize::{TokenDocument, TokenKind};
use super::unicode::GraphemeAdapter;

/// Everything about a label that does not change along its path.
#[derive(Debug)]
pub struct Doc {
    pub tokens: TokenDocument,
    pub protection: Vec<Protection>,
    pub matches: Vec<Match>,
    /// The match covering each token, inner separators included.
    pub token_match: Vec<Option<usize>>,
    pub context: Context,
}

impl Doc {
    pub fn kind(&self, token: usize) -> TokenKind {
        self.tokens.tokens[token].kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    Original,
    /// A replacement; empty when the token was removed or absorbed.
    Text(Arc<str>),
}

#[derive(Debug, Clone)]
pub struct State {
    pub forms: Vec<Form>,
    /// Current grapheme count of each token's form; 0 means removed or absorbed.
    pub graphemes: Vec<u32>,
    /// Sum of `graphemes`, kept in step by `apply`.
    pub total: usize,
    /// Per match: the chain position in use, `None` for the original words.
    pub level: Vec<Option<u8>>,
    pub deleted: Vec<bool>,
}

impl State {
    pub fn initial(doc: &Doc) -> Self {
        let graphemes: Vec<u32> = doc.tokens.tokens.iter().map(|t| t.graphemes).collect();
        Self {
            forms: vec![Form::Original; graphemes.len()],
            total: graphemes.iter().map(|&g| g as usize).sum(),
            graphemes,
            level: doc.matches.iter().map(|m| m.start_level).collect(),
            deleted: vec![false; doc.matches.len()],
        }
    }

    pub fn text<'a>(&'a self, doc: &'a Doc, token: usize) -> &'a str {
        match &self.forms[token] {
            Form::Original => doc.tokens.text(token),
            Form::Text(text) => text,
        }
    }

    pub fn render(&self, doc: &Doc) -> String {
        (0..self.forms.len()).map(|t| self.text(doc, t)).collect()
    }

    pub fn is_empty(&self, token: usize) -> bool {
        self.graphemes[token] == 0
    }

    pub fn apply(&mut self, delta: &Delta) {
        for (token, form, graphemes) in &delta.forms {
            self.total = self.total + *graphemes as usize - self.graphemes[*token] as usize;
            self.forms[*token] = form.clone();
            self.graphemes[*token] = *graphemes;
        }
        if let Some((m, level)) = delta.level {
            self.level[m] = level;
        }
        if let Some(m) = delta.deleted {
            self.deleted[m] = true;
        }
    }
}

/// One step's changes. Only the touched tokens are recorded, so a path is a
/// list of small deltas rather than a copy of the label per step.
#[derive(Debug, Clone)]
pub struct Delta {
    /// (token, new form, its graphemes).
    pub forms: Vec<(usize, Form, u32)>,
    /// New chain position for a match, as (match index, level).
    pub level: Option<(usize, Option<u8>)>,
    /// Match index being deleted.
    pub deleted: Option<usize>,
}

impl Delta {
    /// Inclusive token range touched by `forms`; (0, 0) when it is empty.
    pub fn range(&self) -> (usize, usize) {
        let first = self.forms.iter().map(|f| f.0).min().unwrap_or(0);
        let last = self.forms.iter().map(|f| f.0).max().unwrap_or(0);
        (first, last)
    }
}

/// Punctuation that is part of numeric and identifier structure.
const STRUCTURAL: [char; 6] = ['-', '+', '.', '/', ',', ':'];

/// Whether tokens `left` and `right` may touch with nothing between them.
///
/// Independent numbers, directions, and identifiers keep a separator so they
/// are not silently fused into a different token (`1 2` is not `12`, `N E`
/// is not `NE`, `W7ABC 12` is not `W7ABC12`). A word may take a numeric
/// suffix (`Repeater12`), and words join each other (`CedarCreek`).
pub fn join_allowed(
    doc: &Doc,
    left: usize,
    left_text: &str,
    right: usize,
    right_text: &str,
) -> bool {
    let (lp, rp) = (&doc.protection[left], &doc.protection[right]);
    let (lk, rk) = (doc.kind(left), doc.kind(right));
    let (Some(l_last), Some(r_first)) = (left_text.chars().next_back(), right_text.chars().next())
    else {
        return true;
    };
    let identifier_like = |token: usize, kind| {
        kind == TokenKind::Identifier
            || (kind == TokenKind::Opaque && doc.tokens.tokens[token].has_digit)
            || doc.protection[token].user
            || doc.protection[token].callsign
    };
    let numeric = |token: usize, kind| kind == TokenKind::Number || identifier_like(token, kind);
    let wordish = |token: usize, kind| {
        matches!(kind, TokenKind::Word | TokenKind::Opaque) && !numeric(token, kind)
    };

    if lp.direction && rp.direction {
        return false;
    }
    if numeric(left, lk) && numeric(right, rk) {
        return false;
    }
    if identifier_like(left, lk) && (r_first.is_alphanumeric() || STRUCTURAL.contains(&r_first)) {
        return false;
    }
    if identifier_like(right, rk) && (l_last.is_alphanumeric() || STRUCTURAL.contains(&l_last)) {
        return false;
    }
    if rk == TokenKind::Number {
        let signed = matches!(r_first, '-' | '+');
        let structural = lk == TokenKind::Symbol && STRUCTURAL.contains(&l_last);
        if signed || structural || !(wordish(left, lk) || lk == TokenKind::Symbol) {
            return false;
        }
    }
    !(lk == TokenKind::Number
        && (wordish(right, rk) || (rk == TokenKind::Symbol && STRUCTURAL.contains(&r_first))))
}

/// The nearest non-empty, non-space token before `token`, if any.
pub fn partner_before(doc: &Doc, state: &State, token: usize) -> Option<usize> {
    (0..token)
        .rev()
        .find(|&t| !state.is_empty(t) && doc.kind(t) != TokenKind::Space)
}

/// The nearest non-empty, non-space token after `token`, if any.
pub fn partner_after(doc: &Doc, state: &State, token: usize) -> Option<usize> {
    (token + 1..state.forms.len()).find(|&t| !state.is_empty(t) && doc.kind(t) != TokenKind::Space)
}

/// Extends `first..=last` to take in two non-empty, non-space tokens on each
/// side: enough context for joins and grapheme checks around a change.
pub fn neighborhood(doc: &Doc, state: &State, first: usize, last: usize) -> (usize, usize) {
    let mut lo = first;
    let mut seen = 0;
    while lo > 0 && seen < 2 {
        lo -= 1;
        if !state.is_empty(lo) && doc.kind(lo) != TokenKind::Space {
            seen += 1;
        }
    }
    let mut hi = last;
    seen = 0;
    while hi + 1 < state.forms.len() && seen < 2 {
        hi += 1;
        if !state.is_empty(hi) && doc.kind(hi) != TokenKind::Space {
            seen += 1;
        }
    }
    (lo, hi)
}

/// Checks a proposed step against the rendered text around it and returns
/// the actual grapheme saving, or `None` if the step is not allowed.
///
/// Rejected: steps that save nothing, that make a token boundary stop being a
/// grapheme boundary (two separately written regional indicators fusing into
/// a flag, a mark attaching across a join), or that create an unsafe join.
pub fn validate(
    doc: &Doc,
    state: &State,
    delta: &Delta,
    adapter: &dyn GraphemeAdapter,
) -> Option<usize> {
    let (first, last) = delta.range();
    let (lo, hi) = neighborhood(doc, state, first, last);
    let mut proposed = state.clone_window(lo, hi);
    for (token, form, graphemes) in &delta.forms {
        proposed.0[*token - lo] = form.clone();
        proposed.1[*token - lo] = *graphemes;
    }
    let text_of = |offset: usize| -> &str {
        match &proposed.0[offset] {
            Form::Original => doc.tokens.text(lo + offset),
            Form::Text(text) => text,
        }
    };

    let mut window = String::new();
    let mut starts = Vec::new();
    for offset in 0..=hi - lo {
        let text = text_of(offset);
        if !text.is_empty() {
            starts.push(window.len());
            window.push_str(text);
        }
    }
    let boundaries = adapter.boundaries(&window);
    if starts
        .iter()
        .any(|start| boundaries.binary_search(start).is_err())
    {
        return None;
    }
    let before: usize = state.graphemes[lo..=hi].iter().map(|&g| g as usize).sum();
    let after = boundaries.len() - 1;
    debug_assert_eq!(
        after,
        proposed.1.iter().map(|&g| g as usize).sum::<usize>(),
        "grapheme counts must stay additive across token boundaries"
    );
    let saving = before.checked_sub(after).filter(|&saving| saving > 0)?;

    // Every pair of tokens that now touch, but did not originally, must be a
    // safe join. Only the window is checked: a step cannot affect joins farther
    // than the two neighbors `neighborhood` includes on each side.
    let mut previous: Option<usize> = None;
    for offset in 0..=hi - lo {
        let token = lo + offset;
        if text_of(offset).is_empty() {
            continue;
        }
        if doc.kind(token) == TokenKind::Space {
            previous = None;
            continue;
        }
        if let Some(left) = previous
            && left + 1 != token
            && !join_allowed(doc, left, text_of(left - lo), token, text_of(offset))
        {
            return None;
        }
        previous = Some(token);
    }
    Some(saving)
}

impl State {
    /// Copies the forms and grapheme counts of tokens `lo..=hi` so a step can be trialed
    /// without touching the real state.
    fn clone_window(&self, lo: usize, hi: usize) -> (Vec<Form>, Vec<u32>) {
        (
            self.forms[lo..=hi].to_vec(),
            self.graphemes[lo..=hi].to_vec(),
        )
    }
}
