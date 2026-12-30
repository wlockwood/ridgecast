//! Offline corpus evaluation and benchmarking.
//!
//! Compares the engine with simple, clearly labeled baselines across budgets.
//! These numbers describe fit, protection, and collisions; they say nothing
//! about whether people recognize the output, which needs a reader study.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::engine::{PrepareOptions, ShortenResult, Shortener};
use super::policy::{FallbackMode, Policy};
use super::protect::protect;
use super::tokenize::tokenize;
use super::unicode::lookup_key;
use super::{Context, PinnedSegmenter};

/// The budgets the plan evaluates by default.
pub const DEFAULT_BUDGETS: [usize; 5] = [8, 12, 16, 20, 24];

/// One corpus label. Synthetic safety fixtures must say so, to keep them out
/// of recognition statistics.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CorpusRecord {
    pub id: String,
    pub input: String,
    /// Near-duplicate family, for family-aware splits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_id: Option<String>,
    /// (country, admin1) the label belongs to, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<(String, String)>,
    /// Reviewed short forms a reader would accept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptable: Vec<String>,
    /// Substrings that must never appear in an output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden: Vec<String>,
    #[serde(default)]
    pub synthetic: bool,
}

impl CorpusRecord {
    /// A bare label with no review data, such as a node name from a file.
    pub fn unreviewed(id: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            input: input.into(),
            family_id: None,
            region: None,
            acceptable: Vec::new(),
            forbidden: Vec::new(),
            synthetic: false,
        }
    }
}

/// Parses JSON Lines, skipping blank lines. Errors name the line.
pub fn parse_corpus(jsonl: &str) -> Result<Vec<CorpusRecord>, String> {
    jsonl
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|error| format!("line {}: {error}", index + 1))
        })
        .collect()
}

/// A way of producing a short label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    Engine(FallbackMode),
    /// Keep the first graphemes.
    Tail,
    /// Keep both ends around a one-grapheme ellipsis.
    Middle,
    /// Modeled on R's `abbreviate()`: drop spaces, then lowercase vowels,
    /// then lowercase letters, then anything, right to left, keeping each
    /// word's first character. Not a port of R.
    RInspired,
}

impl Method {
    pub const ALL: [Method; 6] = [
        Method::Engine(FallbackMode::Off),
        Method::Engine(FallbackMode::Prefix),
        Method::Engine(FallbackMode::InternalVowelsThenPrefix),
        Method::Tail,
        Method::Middle,
        Method::RInspired,
    ];

    pub fn id(self) -> String {
        match self {
            Self::Engine(mode) => format!("engine/{}", mode.id()),
            Self::Tail => "baseline/tail".into(),
            Self::Middle => "baseline/middle".into(),
            Self::RInspired => "baseline/r-inspired".into(),
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|method| method.id() == id)
    }
}

/// Context for a corpus record: English, plus the record's region when it has one. Regional
/// aliases therefore apply only to records that declare a region.
fn options_for(record: &CorpusRecord) -> PrepareOptions {
    PrepareOptions {
        context: Context {
            language: Some("en".into()),
            country: record.region.as_ref().map(|r| r.0.clone()),
            admin1: record.region.as_ref().map(|r| r.1.clone()),
            ..Context::default()
        },
        protected_spans: Vec::new(),
    }
}

/// The label `method` produces within `budget`, or `None` for no fit. A label already within the
/// budget is returned unchanged by every method, so differences only show on longer labels.
/// Only the engine can return `None`; the baselines always truncate.
pub fn run(
    shortener: &Shortener,
    method: Method,
    record: &CorpusRecord,
    budget: usize,
) -> Option<String> {
    let adapter = shortener.adapter();
    let graphemes = adapter.split(&record.input);
    if graphemes.len() <= budget {
        return Some(record.input.clone());
    }
    match method {
        Method::Engine(mode) => {
            let shortener = shortener.with_policy(Policy {
                fallback: mode,
                ..Policy::default()
            });
            match shortener.shorten(&record.input, budget, &options_for(record)) {
                Ok(ShortenResult::Fits(fitted)) => Some(fitted.text),
                _ => None,
            }
        }
        Method::Tail => Some(graphemes[..budget].concat()),
        Method::Middle if budget < 3 => Some(graphemes[..budget].concat()),
        Method::Middle => {
            let head = budget / 2;
            let tail = budget - 1 - head;
            Some(format!(
                "{}…{}",
                graphemes[..head].concat(),
                graphemes[graphemes.len() - tail..].concat()
            ))
        }
        Method::RInspired => Some(r_inspired(&graphemes, budget)),
    }
}

/// Drops graphemes right to left in passes (spaces, non-initial vowels, non-initial lowercase
/// letters, anything) until the budget is met. The first grapheme is never dropped, so an
/// unreachable budget yields an empty string.
fn r_inspired(graphemes: &[&str], budget: usize) -> String {
    let space = |g: &str| g.chars().all(char::is_whitespace);
    let initial: Vec<bool> = (0..graphemes.len())
        .map(|i| i == 0 || space(graphemes[i - 1]))
        .collect();
    let lower = |g: &str| g.len() == 1 && g.as_bytes()[0].is_ascii_lowercase();
    let vowel = |g: &str| matches!(g, "a" | "e" | "i" | "o" | "u");
    type Pass<'a> = Box<dyn Fn(&str, bool) -> bool + 'a>;
    let passes: [Pass; 4] = [
        Box::new(|g, _| space(g)),
        Box::new(|g, first| !first && vowel(g)),
        Box::new(|g, first| !first && lower(g)),
        Box::new(|_, _| true),
    ];
    let mut keep = vec![true; graphemes.len()];
    let mut length = graphemes.len();
    for pass in &passes {
        for index in (1..graphemes.len()).rev() {
            if length <= budget {
                break;
            }
            if keep[index] && pass(graphemes[index], initial[index]) {
                keep[index] = false;
                length -= 1;
            }
        }
    }
    if length > budget {
        // Only the first grapheme is left to drop.
        return String::new();
    }
    graphemes
        .iter()
        .zip(&keep)
        .filter_map(|(g, &k)| k.then_some(*g))
        .collect()
}

/// Exact source parts (numbers, identifiers, `Alt`) in order.
fn protected_parts(record: &CorpusRecord) -> Vec<String> {
    let document = tokenize(&record.input, &PinnedSegmenter);
    let protection = protect(&document, &[], &Policy::default().exact_words);
    (0..document.tokens.len())
        .filter(|&t| protection[t].exact)
        .map(|t| document.text(t).to_string())
        .collect()
}

/// Whether every part appears in `text`, left to right without reusing text.
fn contains_in_order(text: &str, parts: &[String]) -> bool {
    let mut rest = text;
    parts.iter().all(|part| match rest.find(part.as_str()) {
        Some(at) => {
            rest = &rest[at + part.len()..];
            true
        }
        None => false,
    })
}

/// Totals for one method at one budget.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub method: String,
    pub budget: usize,
    pub labels: usize,
    /// Labels already within the budget (returned unchanged by every method).
    pub already_fit: usize,
    pub fit: usize,
    /// Fitted labels that kept every protected part, in order.
    pub protected_kept: usize,
    /// Fitted labels that had protected parts to keep.
    pub protected_total: usize,
    /// Records with reviewed acceptable forms.
    pub judged: usize,
    /// Judged records whose output is an acceptable form within the budget.
    /// No-fit counts as a failure here.
    pub acceptable: usize,
    /// Judged records that fit.
    pub judged_fit: usize,
    pub forbidden_hits: usize,
    /// Fitted labels sharing a folded output with an input that differs even
    /// after folding, so names that already clash in the data don't count.
    pub collided: usize,
    /// Graphemes removed across fitted labels.
    pub removed: usize,
}

impl Metrics {
    fn rate(part: usize, whole: usize) -> String {
        if whole == 0 {
            "–".into()
        } else {
            format!("{:.1}%", 100.0 * part as f64 / whole as f64)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EvaluationReport {
    pub profile_id: String,
    pub dictionary_checksum: String,
    /// SHA-256 over the record IDs and inputs, so reports name their corpus.
    pub corpus_hash: String,
    pub records: usize,
    pub synthetic_records: usize,
    pub rows: Vec<Metrics>,
}

/// Hex SHA-256 over record IDs and inputs (NUL-delimited); review data does not affect it.
pub fn corpus_hash(corpus: &[CorpusRecord]) -> String {
    let mut hasher = Sha256::new();
    for record in corpus {
        hasher.update(record.id.as_bytes());
        hasher.update([0]);
        hasher.update(record.input.as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Runs every method at every budget over the corpus.
pub fn evaluate_corpus(
    shortener: &Shortener,
    corpus: &[CorpusRecord],
    methods: &[Method],
    budgets: &[usize],
) -> EvaluationReport {
    let protected: Vec<Vec<String>> = corpus.iter().map(protected_parts).collect();
    let lengths: Vec<usize> = corpus
        .iter()
        .map(|r| shortener.adapter().count(&r.input))
        .collect();
    let folded_inputs: Vec<String> = corpus.iter().map(|r| lookup_key(&r.input)).collect();
    let mut rows = Vec::new();
    for &method in methods {
        for &budget in budgets {
            let outputs: Vec<Option<String>> = corpus
                .iter()
                .map(|record| run(shortener, method, record, budget))
                .collect();
            let mut metrics = Metrics {
                method: method.id(),
                budget,
                labels: corpus.len(),
                ..Metrics::default()
            };
            let mut by_key: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
            for (index, record) in corpus.iter().enumerate() {
                metrics.already_fit += usize::from(lengths[index] <= budget);
                let judged = !record.acceptable.is_empty();
                metrics.judged += usize::from(judged);
                let Some(text) = &outputs[index] else {
                    continue;
                };
                metrics.fit += 1;
                metrics.judged_fit += usize::from(judged);
                metrics.removed += lengths[index] - shortener.adapter().count(text);
                if !protected[index].is_empty() {
                    metrics.protected_total += 1;
                    metrics.protected_kept +=
                        usize::from(contains_in_order(text, &protected[index]));
                }
                metrics.acceptable += usize::from(judged && record.acceptable.contains(text));
                metrics.forbidden_hits += record
                    .forbidden
                    .iter()
                    .filter(|f| text.contains(f.as_str()))
                    .count();
                by_key
                    .entry(lookup_key(text))
                    .or_default()
                    .insert(folded_inputs[index].as_str());
            }
            for index in 0..corpus.len() {
                if let Some(text) = &outputs[index]
                    && by_key[&lookup_key(text)]
                        .iter()
                        .any(|input| *input != folded_inputs[index])
                {
                    metrics.collided += 1;
                }
            }
            rows.push(metrics);
        }
    }
    EvaluationReport {
        profile_id: shortener.profile_id().to_string(),
        dictionary_checksum: shortener.dictionary().manifest.checksum.clone(),
        corpus_hash: corpus_hash(corpus),
        records: corpus.len(),
        synthetic_records: corpus.iter().filter(|r| r.synthetic).count(),
        rows,
    }
}

impl EvaluationReport {
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# Shortname evaluation\n");
        let _ = writeln!(
            out,
            "- Profile: `{}`\n- Corpus: {} labels ({} synthetic), SHA-256 `{}`\n",
            self.profile_id, self.records, self.synthetic_records, self.corpus_hash
        );
        let _ = writeln!(
            out,
            "Fit, protection and collisions only. Recognition needs a reader study.\n"
        );
        let _ = writeln!(
            out,
            "| Method | Budget | Fit | Protected kept | Acceptable (no-fit fails) | Acceptable when fit | Forbidden | Collided | Mean removed |"
        );
        let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|---:|");
        for row in &self.rows {
            let mean = if row.fit == 0 {
                "–".to_string()
            } else {
                format!("{:.2}", row.removed as f64 / row.fit as f64)
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                row.method,
                row.budget,
                Metrics::rate(row.fit, row.labels),
                Metrics::rate(row.protected_kept, row.protected_total),
                Metrics::rate(row.acceptable, row.judged),
                Metrics::rate(row.acceptable, row.judged_fit),
                row.forbidden_hits,
                row.collided,
                mean
            );
        }
        out
    }

    pub fn to_csv(&self) -> String {
        let mut out = String::from(
            "method,budget,labels,already_fit,fit,protected_kept,protected_total,judged,acceptable,judged_fit,forbidden_hits,collided,removed\n",
        );
        for r in &self.rows {
            let _ = writeln!(
                out,
                "{},{},{},{},{},{},{},{},{},{},{},{},{}",
                r.method,
                r.budget,
                r.labels,
                r.already_fit,
                r.fit,
                r.protected_kept,
                r.protected_total,
                r.judged,
                r.acceptable,
                r.judged_fit,
                r.forbidden_hits,
                r.collided,
                r.removed
            );
        }
        out
    }
}

/// One record whose output differs between two methods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyChange {
    pub id: String,
    pub input: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Every record whose output at `budget` changes from `before` to `after`;
/// the reviewable diff for an intentional policy or dictionary change.
pub fn compare_policies(
    before: (&Shortener, Method),
    after: (&Shortener, Method),
    corpus: &[CorpusRecord],
    budget: usize,
) -> Vec<PolicyChange> {
    corpus
        .iter()
        .filter_map(|record| {
            let old = run(before.0, before.1, record, budget);
            let new = run(after.0, after.1, record, budget);
            (old != new).then(|| PolicyChange {
                id: record.id.clone(),
                input: record.input.clone(),
                before: old,
                after: new,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub labels: usize,
    pub budgets: Vec<usize>,
    /// Dictionary compile time, microseconds.
    pub compile_us: u128,
    /// Per `shorten` call (prepare and fit, no caching), in microseconds.
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
    pub calls: usize,
}

/// Times dictionary compilation once, then every label at every budget.
pub fn bench(
    compile: impl FnOnce() -> Shortener,
    corpus: &[CorpusRecord],
    budgets: &[usize],
) -> BenchReport {
    let started = Instant::now();
    let shortener = compile();
    let compile_us = started.elapsed().as_micros();
    let mut samples: Vec<Duration> = Vec::with_capacity(corpus.len() * budgets.len());
    for record in corpus {
        let options = options_for(record);
        for &budget in budgets {
            let started = Instant::now();
            let result = shortener.shorten(&record.input, budget, &options);
            samples.push(started.elapsed());
            std::hint::black_box(result.ok());
        }
    }
    samples.sort_unstable();
    let at = |q: f64| {
        samples
            .get(((samples.len() as f64 - 1.0) * q).round() as usize)
            .map_or(0.0, |d| d.as_secs_f64() * 1e6)
    };
    BenchReport {
        labels: corpus.len(),
        budgets: budgets.to_vec(),
        compile_us,
        p50_us: at(0.50),
        p95_us: at(0.95),
        p99_us: at(0.99),
        max_us: at(1.0),
        calls: samples.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortname::GraphemeAdapter;

    fn fixture() -> Vec<CorpusRecord> {
        parse_corpus(include_str!(
            "../../../../tests/fixtures/shortname/eval-fixture.jsonl"
        ))
        .unwrap()
    }

    fn row(report: &EvaluationReport, method: Method, budget: usize) -> &Metrics {
        report
            .rows
            .iter()
            .find(|r| r.method == method.id() && r.budget == budget)
            .unwrap()
    }

    /// Totals for the hand-audited fixture at budget 8:
    /// - cedar: CedarMtn (acceptable, removes 6); collides with dup-a.
    /// - lookout: no fit without a fallback.
    /// - alt: RptAlt12 (acceptable, keeps Alt and 12, removes 2).
    /// - short: Oak already fits.
    /// - dup-a: Cedar Mtn becomes CedarMtn (removes 1).
    /// - numbers: Stn1 2 (acceptable, keeps 1 and 2, removes 5).
    ///
    /// Tail keeps 8 graphemes: never acceptable, drops 12 from both
    /// protected labels, and leaves the forbidden "Alt " in Rpt Alt.
    #[test]
    fn hand_audited_fixture_totals_are_exact() {
        let corpus = fixture();
        let report = evaluate_corpus(super::super::builtin(), &corpus, &Method::ALL, &[8]);

        let engine = row(&report, Method::Engine(FallbackMode::Off), 8);
        assert_eq!(
            (
                engine.labels,
                engine.already_fit,
                engine.fit,
                engine.protected_kept,
                engine.protected_total,
                engine.judged,
                engine.acceptable,
                engine.judged_fit,
                engine.forbidden_hits,
                engine.collided,
                engine.removed,
            ),
            (6, 1, 5, 2, 2, 3, 3, 3, 0, 2, 14)
        );

        let tail = row(&report, Method::Tail, 8);
        assert_eq!(
            (
                tail.fit,
                tail.protected_kept,
                tail.protected_total,
                tail.acceptable,
                tail.forbidden_hits,
                tail.collided,
            ),
            (6, 0, 2, 0, 1, 0)
        );
    }

    #[test]
    fn baselines_respect_the_budget_and_count_graphemes() {
        let shortener = super::super::builtin();
        let record = CorpusRecord::unreviewed("x", "📡 Cedar Mountain Repeater");
        for method in Method::ALL {
            for budget in [0, 1, 3, 8, 12] {
                if let Some(text) = run(shortener, method, &record, budget) {
                    assert!(
                        PinnedSegmenter.count(&text) <= budget,
                        "{}: {text:?}",
                        method.id()
                    );
                }
            }
        }
        assert_eq!(
            run(shortener, Method::Middle, &record, 8).unwrap(),
            "📡 Ce…ter"
        );
        // Traced by hand through the documented passes (spaces; inner vowels
        // right to left; then lowercase right to left). Not R's own output.
        assert_eq!(
            run(
                shortener,
                Method::RInspired,
                &CorpusRecord::unreviewed("r", "International Business Machines"),
                8
            )
            .unwrap(),
            "IntrntBM"
        );
    }

    #[test]
    fn policy_diffs_list_only_changed_records() {
        let shortener = super::super::builtin();
        let changes = compare_policies(
            (shortener, Method::Engine(FallbackMode::Off)),
            (shortener, Method::Engine(FallbackMode::Prefix)),
            &fixture(),
            8,
        );
        let ids: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["lookout"]);
        assert_eq!(changes[0].before, None);
        assert_eq!(changes[0].after.as_deref(), Some("CougLook"));
    }

    #[test]
    fn reports_render_every_row() {
        let report = evaluate_corpus(
            super::super::builtin(),
            &fixture(),
            &[Method::Engine(FallbackMode::Off), Method::Tail],
            &[8, 12],
        );
        assert_eq!(report.to_markdown().matches("\n| engine/off |").count(), 2);
        assert_eq!(report.to_csv().lines().count(), 5);
        assert_eq!(report.synthetic_records, 6);
    }

    #[test]
    fn the_benchmark_times_every_call() {
        let report = bench(|| super::super::builtin().clone(), &fixture(), &[8, 12]);
        assert_eq!(report.calls, 12);
        assert!(report.p50_us <= report.max_us);
    }
}
