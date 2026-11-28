//! Path generation and the public `Shortener` / `PreparedName` API.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use super::candidates::{self, Action, Inputs};
use super::dictionary::compile::{CompiledDictionary, Overrides, compile_packs};
use super::dictionary::matching::{Context, match_document};
use super::dictionary::schema::{DictionaryPack, SourceRegister, validate_pack};
use super::dictionary::{BUILTIN_PACKS, BUILTIN_SOURCES};
use super::error::{PackValidationError, ShortenError};
use super::policy::{CandidateKey, POLICY_VERSION, Policy, Tier};
use super::protect::{protect, validate_spans};
use super::render::{Delta, Doc, State, neighborhood, validate};
use super::tokenize::{TokenKind, tokenize};
use super::unicode::{GraphemeAdapter, PinnedSegmenter, validate_input};

/// Everything a shortener is built from.
#[derive(Debug, Clone)]
pub struct ShortenerConfig {
    pub packs: Vec<DictionaryPack>,
    pub sources: SourceRegister,
    pub overrides: Overrides,
    pub policy: Policy,
    pub adapter: Arc<dyn GraphemeAdapter>,
}

impl ShortenerConfig {
    /// The packs shipped with RidgeCast, the default policy (no mechanical
    /// fallback), and the pinned segmenter.
    pub fn builtin() -> Result<Self, PackValidationError> {
        let adapter: Arc<dyn GraphemeAdapter> = Arc::new(PinnedSegmenter);
        let sources = SourceRegister::parse(BUILTIN_SOURCES)?;
        let packs = BUILTIN_PACKS
            .iter()
            .map(|(_, json)| validate_pack(json, &sources, adapter.as_ref()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            packs,
            sources,
            overrides: Overrides::default(),
            policy: Policy::default(),
            adapter,
        })
    }
}

/// Per-label options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct PrepareOptions {
    pub context: Context,
    /// Spans to preserve exactly, in UTF-8 byte offsets. They must fall on
    /// grapheme boundaries and may not overlap.
    pub protected_spans: Vec<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Unchanged,
    /// Only whitespace, approved forms, and declared-redundant deletions.
    Conventional,
    /// At least one mechanical step.
    Mechanical,
}

/// One accepted step. The original label plus these events is enough to
/// rebuild every state on the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformEvent {
    pub rule_id: Arc<str>,
    pub tier: Tier,
    pub token_ids: Vec<u32>,
    /// UTF-8 byte spans of the affected source tokens.
    pub spans: Vec<Range<usize>>,
    /// The affected tokens' text before and after the step.
    pub before: String,
    pub after: String,
    pub graphemes_before: usize,
    pub graphemes_after: usize,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateSummary {
    pub text: String,
    pub graphemes: usize,
}

/// Why a still-too-long token could not be reduced further (see `NotFitted::blocked_by`).
/// `code` gives the stable string form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlockReason {
    ExactToken,
    TerminalForm,
    ProtectedBoundary,
    FallbackDisabled,
    NoReducingRule,
}

impl BlockReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::ExactToken => "exact-token",
            Self::TerminalForm => "terminal-form",
            Self::ProtectedBoundary => "protected-boundary",
            Self::FallbackDisabled => "fallback-disabled",
            Self::NoReducingRule => "no-reducing-rule",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    pub reason: BlockReason,
    pub token_ids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fitted {
    pub text: String,
    /// Length of `text` in extended grapheme clusters.
    pub graphemes: usize,
    pub quality: Quality,
    /// Steps taken, empty when the label already fit. Rebuilds `text` from the original.
    pub trace: Vec<TransformEvent>,
    pub profile_id: Arc<str>,
}

/// No state on the configured path fits. There is deliberately no `text`:
/// `last_candidate` is a diagnostic, not an answer, and not a proof that no
/// shorter alternative exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFitted {
    pub last_candidate: CandidateSummary,
    pub blocked_by: Vec<Blocker>,
    pub trace: Vec<TransformEvent>,
    pub profile_id: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortenResult {
    Fits(Fitted),
    NoFit(NotFitted),
}

impl ShortenResult {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Fits(fitted) => Some(&fitted.text),
            Self::NoFit(_) => None,
        }
    }

    pub fn trace(&self) -> &[TransformEvent] {
        match self {
            Self::Fits(fitted) => &fitted.trace,
            Self::NoFit(not_fitted) => &not_fitted.trace,
        }
    }
}

/// Compiled, immutable, and cheap to clone.
#[derive(Debug, Clone)]
pub struct Shortener {
    dictionary: Arc<CompiledDictionary>,
    adapter: Arc<dyn GraphemeAdapter>,
    policy: Arc<Policy>,
    profile_id: Arc<str>,
}

impl Shortener {
    /// Validates and compiles the packs once. Compilation is the expensive step, so build one
    /// `Shortener` and reuse or `with_policy` it rather than rebuilding per label.
    pub fn new(config: ShortenerConfig) -> Result<Self, PackValidationError> {
        let dictionary = compile_packs(
            &config.packs,
            &config.overrides,
            &config.sources,
            config.adapter.as_ref(),
        )?;
        Ok(Self::assemble(
            Arc::new(dictionary),
            config.adapter,
            config.policy,
        ))
    }

    /// The profile id names everything that can change output (policy version, fallback,
    /// segmenter, dictionary checksum), so results recorded under it are reproducible.
    fn assemble(
        dictionary: Arc<CompiledDictionary>,
        adapter: Arc<dyn GraphemeAdapter>,
        policy: Policy,
    ) -> Self {
        let profile_id = format!(
            "ridgecast-shortname/policy-{POLICY_VERSION}/fallback-{}/{}/dict-{}",
            policy.fallback.id(),
            adapter.id(),
            &dictionary.manifest.checksum[..16],
        );
        Self {
            dictionary,
            adapter,
            policy: Arc::new(policy),
            profile_id: profile_id.into(),
        }
    }

    /// The same dictionary under another policy, without recompiling.
    pub fn with_policy(&self, policy: Policy) -> Self {
        Self::assemble(self.dictionary.clone(), self.adapter.clone(), policy)
    }

    pub fn dictionary(&self) -> &CompiledDictionary {
        &self.dictionary
    }

    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn adapter(&self) -> &dyn GraphemeAdapter {
        self.adapter.as_ref()
    }

    /// Analyzes a label once so it can be fitted to many limits.
    pub fn prepare(
        &self,
        input: &str,
        options: &PrepareOptions,
    ) -> Result<PreparedName, ShortenError> {
        validate_input(input)?;
        let tokens = tokenize(input, self.adapter.as_ref());
        let spans = validate_spans(&tokens, &options.protected_spans)?;
        for entity in &options.context.entities {
            // Entity spans may overlap each other, but must address whole
            // clusters of this input.
            validate_spans(&tokens, std::slice::from_ref(&entity.span))?;
        }
        let mut protection = protect(&tokens, &spans, &self.policy.exact_words);
        let matches = match_document(&tokens, &mut protection, &self.dictionary, &options.context);
        let mut token_match = vec![None; tokens.tokens.len()];
        for (index, found) in matches.iter().enumerate() {
            token_match[found.first..=found.last]
                .iter_mut()
                .for_each(|slot| *slot = Some(index));
        }
        let doc = Doc {
            tokens,
            protection,
            matches,
            token_match,
            context: options.context.clone(),
        };
        let initial = State::initial(&doc);
        Ok(PreparedName {
            shortener: self.clone(),
            path: RefCell::new(Path::new(&initial)),
            initial,
            doc,
        })
    }

    /// One-shot `prepare` then `fit`. Prefer `prepare` when fitting one label to several limits.
    pub fn shorten(
        &self,
        input: &str,
        max_graphemes: usize,
        options: &PrepareOptions,
    ) -> Result<ShortenResult, ShortenError> {
        Ok(self.prepare(input, options)?.fit(max_graphemes))
    }
}

/// One accepted step on the path: how to apply it and how to report it.
struct Step {
    delta: Delta,
    event: TransformEvent,
    mechanical: bool,
}

/// The candidate pool, indexed so a step only regenerates what it touched.
struct Pool {
    ordered: BTreeMap<CandidateKey, Action>,
    by_anchor: Vec<Vec<CandidateKey>>,
}

/// The single limit-independent path, extended lazily and cached across `fit` calls.
struct Path {
    steps: Vec<Step>,
    /// State after the last accepted step.
    frontier: State,
    /// Built on first advance.
    pool: Option<Pool>,
    /// No candidate remains; the frontier is the end of the path.
    exhausted: bool,
}

impl Path {
    fn new(initial: &State) -> Self {
        Self {
            steps: Vec::new(),
            frontier: initial.clone(),
            pool: None,
            exhausted: false,
        }
    }

    fn graphemes(&self) -> usize {
        self.frontier.total
    }
}

/// A label analyzed once. Fitting different limits, in any order, walks the
/// same deterministic path and stops at the first state that fits.
/// The path cache is in a `RefCell`, so a `PreparedName` is not `Sync`; share the `Shortener`
/// across threads and prepare per thread.
pub struct PreparedName {
    shortener: Shortener,
    doc: Doc,
    initial: State,
    path: RefCell<Path>,
}

impl std::fmt::Debug for PreparedName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedName")
            .field("input", &self.doc.tokens.source)
            .finish_non_exhaustive()
    }
}

impl PreparedName {
    pub fn input(&self) -> &str {
        &self.doc.tokens.source
    }

    pub fn graphemes(&self) -> usize {
        self.initial.total
    }

    /// Fits the label to `max_graphemes` clusters. The path only ever gets shorter, so the first
    /// step at or under the limit is found by binary search; the path is extended on demand and
    /// reused by later calls. `NoFit` carries the end of the path as a diagnostic only.
    pub fn fit(&self, max_graphemes: usize) -> ShortenResult {
        let profile_id = self.shortener.profile_id.clone();
        if self.initial.total <= max_graphemes {
            return ShortenResult::Fits(Fitted {
                text: self.doc.tokens.source.clone(),
                graphemes: self.initial.total,
                quality: Quality::Unchanged,
                trace: Vec::new(),
                profile_id,
            });
        }
        let mut path = self.path.borrow_mut();
        while path.graphemes() > max_graphemes && !path.exhausted {
            self.advance(&mut path);
        }
        let first_fit = path
            .steps
            .partition_point(|step| step.event.graphemes_after > max_graphemes);
        if first_fit < path.steps.len() {
            let steps = &path.steps[..=first_fit];
            let mut state = self.initial.clone();
            for step in steps {
                state.apply(&step.delta);
            }
            return ShortenResult::Fits(Fitted {
                text: state.render(&self.doc),
                graphemes: state.total,
                quality: if steps.iter().any(|s| s.mechanical) {
                    Quality::Mechanical
                } else {
                    Quality::Conventional
                },
                trace: steps.iter().map(|s| s.event.clone()).collect(),
                profile_id,
            });
        }
        ShortenResult::NoFit(NotFitted {
            last_candidate: CandidateSummary {
                text: path.frontier.render(&self.doc),
                graphemes: path.frontier.total,
            },
            blocked_by: self.blockers(&path.frontier),
            trace: path.steps.iter().map(|s| s.event.clone()).collect(),
            profile_id,
        })
    }

    fn inputs(&self) -> Inputs<'_> {
        Inputs {
            doc: &self.doc,
            dictionary: &self.shortener.dictionary,
            policy: &self.shortener.policy,
        }
    }

    /// Regenerates the candidates owned by each listed anchor, replacing its old entries.
    fn refresh(&self, pool: &mut Pool, state: &State, anchors: impl IntoIterator<Item = usize>) {
        let inputs = self.inputs();
        for anchor in anchors {
            for key in pool.by_anchor[anchor].drain(..) {
                pool.ordered.remove(&key);
            }
            for candidate in candidates::for_anchor(&inputs, state, anchor) {
                pool.by_anchor[anchor].push(candidate.key.clone());
                pool.ordered.insert(candidate.key, candidate.action);
            }
        }
    }

    /// Accepts the next valid candidate, or marks the path exhausted.
    fn advance(&self, path: &mut Path) {
        let Path {
            steps,
            frontier,
            pool,
            exhausted,
        } = path;
        let pool = pool.get_or_insert_with(|| {
            let mut pool = Pool {
                ordered: BTreeMap::new(),
                by_anchor: vec![Vec::new(); frontier.forms.len()],
            };
            self.refresh(&mut pool, frontier, 0..frontier.forms.len());
            pool
        });
        let inputs = self.inputs();
        let adapter = self.shortener.adapter.as_ref();
        while let Some((key, action)) = pool.ordered.pop_first() {
            pool.by_anchor[key.anchor].retain(|k| *k != key);
            let Some(delta) = candidates::delta(&inputs, frontier, &action) else {
                continue;
            };
            // A rejected candidate stays out until something near it changes,
            // which is exactly when re-checking it could give another answer.
            let Some(saving) = validate(&self.doc, frontier, &delta, adapter) else {
                continue;
            };
            let (first, last) = delta.range();
            let (lo, hi) = neighborhood(&self.doc, frontier, first, last);
            let before_total = frontier.total;
            let before: String = (first..=last)
                .map(|t| frontier.text(&self.doc, t))
                .collect();
            frontier.apply(&delta);
            debug_assert_eq!(frontier.total + saving, before_total);
            let after: String = (first..=last)
                .map(|t| frontier.text(&self.doc, t))
                .collect();
            let touched: Vec<usize> = (first..=last)
                .filter(|&t| delta.forms.iter().any(|f| f.0 == t))
                .collect();
            let event = TransformEvent {
                reason: candidates::reason(&action, &key.rule_id),
                rule_id: key.rule_id,
                tier: key.tier,
                token_ids: touched
                    .iter()
                    .map(|&t| self.doc.tokens.tokens[t].id)
                    .collect(),
                spans: touched
                    .iter()
                    .map(|&t| self.doc.tokens.tokens[t].span.clone())
                    .collect(),
                before,
                after,
                graphemes_before: before_total,
                graphemes_after: frontier.total,
            };
            steps.push(Step {
                mechanical: matches!(action, Action::Mechanical { .. }),
                delta,
                event,
            });
            let mut anchors: Vec<usize> = (lo..=hi).collect();
            anchors.extend(
                self.doc
                    .matches
                    .iter()
                    .filter(|m| m.first <= hi && m.last >= lo)
                    .map(|m| m.first),
            );
            anchors.sort_unstable();
            anchors.dedup();
            self.refresh(pool, frontier, anchors);
            return;
        }
        *exhausted = true;
    }

    /// Why the end of the path is still too long, grouped by reason.
    fn blockers(&self, state: &State) -> Vec<Blocker> {
        let doc = &self.doc;
        let mut grouped: BTreeMap<BlockReason, Vec<u32>> = BTreeMap::new();
        for token in 0..state.forms.len() {
            if state.is_empty(token) {
                continue;
            }
            let protection = &doc.protection[token];
            let reason = if doc.kind(token) == TokenKind::Space {
                BlockReason::ProtectedBoundary
            } else if protection.exact {
                BlockReason::ExactToken
            } else if doc.token_match[token].is_some() || protection.no_mechanical {
                BlockReason::TerminalForm
            } else if candidates::mechanically_eligible(doc, token)
                && self.shortener.policy.fallback == super::policy::FallbackMode::Off
                && doc.tokens.tokens[token].graphemes > 3
            {
                BlockReason::FallbackDisabled
            } else {
                BlockReason::NoReducingRule
            };
            grouped
                .entry(reason)
                .or_default()
                .push(doc.tokens.tokens[token].id);
        }
        grouped
            .into_iter()
            .map(|(reason, token_ids)| Blocker { reason, token_ids })
            .collect()
    }
}

#[cfg(test)]
impl PreparedName {
    /// Every state on the incremental path as (rule, rendered text).
    pub(crate) fn path_texts(&self) -> Vec<(Arc<str>, String)> {
        let _ = self.fit(0);
        let path = self.path.borrow();
        let mut state = self.initial.clone();
        path.steps
            .iter()
            .map(|step| {
                state.apply(&step.delta);
                (step.event.rule_id.clone(), state.render(&self.doc))
            })
            .collect()
    }

    /// The same path computed naively: every candidate regenerated and
    /// re-sorted at every step. The incremental pool must agree with it.
    pub(crate) fn naive_path_texts(&self) -> Vec<(Arc<str>, String)> {
        let inputs = self.inputs();
        let adapter = self.shortener.adapter.as_ref();
        let mut state = self.initial.clone();
        let mut out = Vec::new();
        'steps: loop {
            let mut all: Vec<_> = (0..state.forms.len())
                .flat_map(|anchor| candidates::for_anchor(&inputs, &state, anchor))
                .collect();
            all.sort_by(|a, b| a.key.cmp(&b.key));
            for candidate in all {
                let Some(delta) = candidates::delta(&inputs, &state, &candidate.action) else {
                    continue;
                };
                if validate(&self.doc, &state, &delta, adapter).is_some() {
                    state.apply(&delta);
                    out.push((candidate.key.rule_id, state.render(&self.doc)));
                    continue 'steps;
                }
            }
            return out;
        }
    }
}
