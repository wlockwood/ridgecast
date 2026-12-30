//! Engine-level tests for shortname generation.

use std::ops::Range;

use super::dictionary::schema::{DictionaryEntry, EntryKind, EntryStatus, validate_entry};
use super::dictionary::{BUILTIN_PACKS, BUILTIN_SOURCES, DictionaryPack, SourceRegister};
use super::*;

fn shortener() -> &'static Shortener {
    builtin()
}

fn context(country: Option<&str>, admin1: Option<&str>) -> PrepareOptions {
    PrepareOptions {
        context: Context {
            language: Some("en".into()),
            country: country.map(Into::into),
            admin1: admin1.map(Into::into),
            ..Context::default()
        },
        protected_spans: Vec::new(),
    }
}

fn en() -> PrepareOptions {
    context(None, None)
}

fn washington() -> PrepareOptions {
    context(Some("US"), Some("WA"))
}

fn span_of(input: &str, part: &str) -> Range<usize> {
    let start = input.find(part).expect("part is in input");
    start..start + part.len()
}

fn with_fallback(mode: FallbackMode) -> Shortener {
    shortener().with_policy(Policy {
        fallback: mode,
        ..Policy::default()
    })
}

fn fit(input: &str, max: usize, options: &PrepareOptions) -> ShortenResult {
    shortener().shorten(input, max, options).unwrap()
}

#[track_caller]
fn fits(input: &str, max: usize, options: &PrepareOptions) -> String {
    match fit(input, max, options) {
        ShortenResult::Fits(fitted) => fitted.text,
        ShortenResult::NoFit(not) => panic!(
            "{input:?} did not fit {max}; last {:?}",
            not.last_candidate.text
        ),
    }
}

/// Every distinct state on the path, longest first, as the harness sees it
/// through `fit` alone.
fn states(shortener: &Shortener, input: &str, options: &PrepareOptions) -> Vec<String> {
    let prepared = shortener.prepare(input, options).unwrap();
    let mut seen = vec![input.to_string()];
    for limit in (0..prepared.graphemes()).rev() {
        if let ShortenResult::Fits(fitted) = prepared.fit(limit)
            && seen.last() != Some(&fitted.text)
        {
            seen.push(fitted.text);
        }
    }
    seen
}

// ---------------------------------------------------------------- contract

#[test]
fn a_label_that_fits_is_returned_exactly() {
    for input in ["  Cedar  Creek ", "MOUNTAIN", "Cafe\u{301} Ridge", ""] {
        let ShortenResult::Fits(fitted) = fit(input, 100, &en()) else {
            panic!("fits");
        };
        assert_eq!(fitted.text, input);
        assert_eq!(fitted.quality, Quality::Unchanged);
        assert!(fitted.trace.is_empty());
    }
    // Exactly at the limit counts as fitting.
    assert_eq!(fits("Cedar Mountain", 14, &en()), "Cedar Mountain");
}

#[test]
fn empty_fits_zero_but_a_protected_label_does_not() {
    assert_eq!(fits("", 0, &en()), "");
    assert!(matches!(fit("Alt", 0, &en()), ShortenResult::NoFit(_)));
    // Whitespace-only input may tidy away to nothing.
    assert_eq!(fits("   ", 0, &en()), "");
}

#[test]
fn the_configured_olympia_example_reaches_its_checkpoints() {
    let input = "Olympia North Mountain Repeater Alt 12";
    let path = states(shortener(), input, &washington());
    for checkpoint in [
        "OlympiaNorthMountainRepeaterAlt12",
        "OlympiaNorthMtnRptAlt12",
        "OlympiaNMtnRptAlt12",
        "OlyNMtnRptAlt12",
    ] {
        assert!(
            path.iter().any(|s| s == checkpoint),
            "{checkpoint} not in {path:#?}"
        );
    }
    assert_eq!(fits(input, 15, &washington()), "OlyNMtnRptAlt12");
    let ShortenResult::Fits(fitted) = fit(input, 15, &washington()) else {
        unreachable!()
    };
    assert_eq!(fitted.graphemes, 15);
    assert_eq!(fitted.quality, Quality::Conventional);
}

#[test]
fn the_first_fitting_state_is_returned_and_every_step_is_shorter() {
    let input = "West Cedar Mountain Repeater 7";
    let prepared = shortener().prepare(input, &en()).unwrap();
    let ShortenResult::NoFit(end) = prepared.fit(0) else {
        panic!("cannot reach zero")
    };
    let mut previous = prepared.graphemes();
    for event in &end.trace {
        assert_eq!(event.graphemes_before, previous);
        assert!(event.graphemes_after < event.graphemes_before);
        previous = event.graphemes_after;
    }
    // A limit between two states returns the longer (first fitting) one.
    for (index, event) in end.trace.iter().enumerate() {
        let ShortenResult::Fits(fitted) = prepared.fit(event.graphemes_after) else {
            panic!("state fits its own length")
        };
        assert_eq!(fitted.trace.len(), index + 1);
    }
}

#[test]
fn the_limit_never_changes_earlier_steps_and_call_order_does_not_matter() {
    let input = "South Fork Thornton Creek Repeater Alt 3";
    let limits = [40, 3, 25, 18, 33, 0, 21, 12];
    let fresh: Vec<_> = limits
        .iter()
        .map(|&limit| fit(input, limit, &en()))
        .collect();
    let prepared = shortener().prepare(input, &en()).unwrap();
    for (&limit, expected) in limits.iter().zip(&fresh) {
        assert_eq!(&prepared.fit(limit), expected);
    }
    let mut traces: Vec<_> = fresh.iter().map(|r| r.trace().to_vec()).collect();
    traces.sort_by_key(Vec::len);
    for pair in traces.windows(2) {
        assert_eq!(pair[0], pair[1][..pair[0].len()]);
    }
}

#[test]
fn no_fit_has_no_text_and_keeps_protected_parts() {
    let ShortenResult::NoFit(not) = fit("Alt 12", 3, &en()) else {
        panic!("Alt 12 cannot fit three");
    };
    assert_eq!(not.last_candidate.text, "Alt12");
    assert_eq!(not.last_candidate.graphemes, 5);
    assert!(
        not.blocked_by
            .iter()
            .any(|b| b.reason == BlockReason::ExactToken && b.token_ids.len() == 2)
    );
    assert!(fit("Alt 12", 3, &en()).text().is_none());
}

#[test]
fn oversized_input_is_rejected_not_truncated() {
    let giant = format!("e{}", "\u{301}".repeat(MAX_INPUT_UTF16_UNITS + 1));
    assert!(matches!(
        shortener().shorten(&giant, 5, &en()),
        Err(ShortenError::InputTooLong { .. })
    ));
}

// -------------------------------------------------------------- protection

#[test]
fn independent_numbers_are_never_fused() {
    for state in states(shortener(), "Repeater 1 2", &en()) {
        assert!(!state.contains("12"), "{state}");
    }
    for state in states(shortener(), "W7ABC 12 Ridge", &en()) {
        assert!(!state.contains("W7ABC12"), "{state}");
    }
}

#[test]
fn numeric_structure_is_preserved() {
    let end = states(shortener(), "Hill v1.2 -12 1/2 007", &en());
    let last = end.last().unwrap();
    for part in ["v1.2", "-12", "1/2", "007"] {
        assert!(last.contains(part), "{last}");
    }
    // A word may take a number suffix, but a sign is not swallowed.
    assert!(!last.contains("Hill-12") && !last.contains("v1.2-12"));
}

#[test]
fn independent_directions_keep_their_separator() {
    let path = states(shortener(), "North East Ridge", &en());
    assert_eq!(path.last().unwrap(), "N ERdg");
    assert!(path.iter().all(|s| !s.contains("NE")), "{path:#?}");
    let path = states(shortener(), "Ridge N E", &en());
    assert!(path.iter().all(|s| !s.contains("NE")));
    // An approved single direction is never cut down further.
    let path = states(shortener(), "Northeast Peak", &en());
    assert_eq!(path.last().unwrap(), "NEPeak");
}

#[test]
fn substrings_are_not_dictionary_matches() {
    let path = states(shortener(), "Northgate Saltwater Roadrunner", &en());
    assert_eq!(path.last().unwrap(), "NorthgateSaltwaterRoadrunner");
}

#[test]
fn alt_is_preserved_exactly_in_any_case() {
    assert_eq!(
        states(shortener(), "Cedar ALT 2", &en()).last().unwrap(),
        "CedarALT2"
    );
    let fallback = with_fallback(FallbackMode::Prefix);
    let last = states(&fallback, "Mountainview alt", &en()).pop().unwrap();
    assert!(last.ends_with("alt"), "{last}");
}

#[test]
fn caller_protected_spans_beat_the_dictionary() {
    let input = "Phinney Ridge Tower";
    let mut options = en();
    options.protected_spans = vec![span_of(input, "Ridge")];
    let last = states(shortener(), input, &options).pop().unwrap();
    assert!(last.contains("Ridge"), "{last}");
    assert!(last.contains("Twr"), "{last}");
}

#[test]
fn already_abbreviated_input_is_not_expanded_or_mangled() {
    let fallback = with_fallback(FallbackMode::InternalVowelsThenPrefix);
    let last = states(&fallback, "PDX Mtn Rpt Oly Comm Bldg", &en())
        .pop()
        .unwrap();
    assert_eq!(last, "PDXMtnRptOlyCommBldg");
    // An unknown compacted word is one opaque word, not CedarCreek.
    let last = states(shortener(), "CedarCrk Lookout", &en())
        .pop()
        .unwrap();
    assert_eq!(last, "CedarCrkLookout");
}

// -------------------------------------------------------- context & phrases

#[test]
fn a_qualified_state_phrase_takes_the_state_code() {
    let input = "North Carolina Relay";
    let mut options = en();
    options.context.entities = vec![EntitySpan {
        span: span_of(input, "North Carolina"),
        kind: "admin1".into(),
        id: Some("US-NC".into()),
    }];
    assert_eq!(
        states(shortener(), input, &options).pop().unwrap(),
        "NCRelay"
    );
    // Unqualified, North is a direction and Carolina is left alone.
    assert_eq!(
        states(shortener(), input, &en()).pop().unwrap(),
        "NCarolinaRelay"
    );
}

#[test]
fn washington_needs_a_qualifying_span_and_mount_washington_never_gets_one() {
    let path = states(shortener(), "Mount Washington Lookout", &washington());
    assert_eq!(path.last().unwrap(), "MtWashingtonLookout");
    assert!(path.iter().all(|s| !s.contains("WA")));
    assert_eq!(
        states(shortener(), "Washington Pass", &en()).pop().unwrap(),
        "WashingtonPass"
    );
}

#[test]
fn regional_aliases_apply_only_in_their_region() {
    let oregon = context(Some("US"), Some("OR"));
    assert_eq!(
        states(shortener(), "Portland Hills", &oregon)
            .pop()
            .unwrap(),
        "PDXHills"
    );
    for options in [washington(), en(), context(Some("US"), None)] {
        assert_eq!(
            states(shortener(), "Portland Hills", &options)
                .pop()
                .unwrap(),
            "PortlandHills"
        );
    }
    // Portland, Maine is not PDX.
    let maine = context(Some("US"), Some("ME"));
    assert_eq!(
        states(shortener(), "Portland", &maine).pop().unwrap(),
        "Portland"
    );
}

#[test]
fn dictionary_forms_use_canonical_casing_and_unchanged_words_keep_theirs() {
    assert_eq!(
        states(shortener(), "MOUNTAIN view", &en()).pop().unwrap(),
        "Mtnview"
    );
    assert_eq!(
        states(shortener(), "cedar creek", &en()).pop().unwrap(),
        "cedarCrk"
    );
}

#[test]
fn feature_words_are_not_dropped_to_meet_a_limit() {
    let creek = states(shortener(), "Cedar Creek", &en()).pop().unwrap();
    let lake = states(shortener(), "Cedar Lake", &en()).pop().unwrap();
    assert_eq!((creek.as_str(), lake.as_str()), ("CedarCrk", "CedarLk"));
}

#[test]
fn redundant_words_go_only_when_the_application_says_so() {
    let mut options = en();
    assert_eq!(
        states(shortener(), "Cougar Repeater", &options)
            .pop()
            .unwrap(),
        "CougarRpt"
    );
    options.context.redundant_tags = vec!["device-type:repeater".into()];
    let path = states(shortener(), "Cougar Repeater", &options);
    assert_eq!(
        path,
        ["Cougar Repeater", "CougarRepeater", "CougarRpt", "Cougar"]
    );
    // The last word is never deleted.
    assert_eq!(
        states(shortener(), "Repeater", &options).pop().unwrap(),
        "Rpt"
    );
}

// ----------------------------------------------------------------- unicode

#[test]
fn joins_never_fuse_separate_grapheme_clusters() {
    let path = states(shortener(), "🇺 🇸 Ridge", &en());
    assert!(path.iter().all(|s| s.starts_with("🇺 🇸")), "{path:#?}");
    // A separator before a combining mark is part of a symbol cluster.
    let path = states(shortener(), "Ridge \u{301} Top", &en());
    assert!(path.iter().all(|s| s.contains(" \u{301}")), "{path:#?}");
}

#[test]
fn clusters_count_once_and_other_scripts_are_left_alone() {
    assert_eq!(fits("📡 Mountain Tower", 9, &en()), "📡MtnTower");
    let fallback = with_fallback(FallbackMode::Prefix);
    let last = states(&fallback, "東京 タワー Mountain", &en())
        .pop()
        .unwrap();
    assert_eq!(last, "東京タワーMtn");
    let last = states(&fallback, "Cafe\u{301} Ridgeline", &en())
        .pop()
        .unwrap();
    assert_eq!(last, "Cafe\u{301}Rid");
    assert_eq!(PinnedSegmenter.count(&last), 7);
}

// ---------------------------------------------------------------- fallback

#[test]
fn mechanical_fallback_is_off_by_default_and_marked_when_used() {
    let ShortenResult::NoFit(not) = fit("Cougar Lookout", 8, &en()) else {
        panic!("needs the fallback")
    };
    assert!(
        not.blocked_by
            .iter()
            .any(|b| b.reason == BlockReason::FallbackDisabled)
    );
    let fallback = with_fallback(FallbackMode::InternalVowelsThenPrefix);
    let ShortenResult::Fits(fitted) = fallback.shorten("Cougar Lookout", 8, &en()).unwrap() else {
        panic!("fallback fits");
    };
    assert_eq!(fitted.quality, Quality::Mechanical);
    assert!(fitted.graphemes <= 8);
    assert_eq!(fitted.text, "CogrLokt");
}

#[test]
fn the_fallback_shortens_the_longest_word_first() {
    let fallback = with_fallback(FallbackMode::Prefix);
    let path = states(&fallback, "Cedar Duwamish", &en());
    assert_eq!(path[2], "CedarDuwamis");
}

// ------------------------------------------------------------- dictionaries

fn sources() -> SourceRegister {
    SourceRegister::parse(BUILTIN_SOURCES).unwrap()
}

fn entry(id: &str, matched: &[&str], forms: &[&str]) -> DictionaryEntry {
    DictionaryEntry {
        id: id.into(),
        match_tokens: matched.iter().map(|s| s.to_string()).collect(),
        forms: forms.iter().map(|s| s.to_string()).collect(),
        kind: EntryKind::Feature,
        tier: 2,
        priority: 100,
        requires: Default::default(),
        must_represent: false,
        allow_mechanical: false,
        exact: false,
        removable_when: Vec::new(),
        label: None,
        source_refs: vec!["ridgecast-user-override".into()],
        status: EntryStatus::Approved,
    }
}

fn custom(entries: Vec<DictionaryEntry>) -> Result<Shortener, PackValidationError> {
    Shortener::new(ShortenerConfig {
        packs: vec![DictionaryPack {
            id: "test".into(),
            version: "1".into(),
            schema_version: 1,
            language: "en".into(),
            description: String::new(),
            source_refs: vec!["ridgecast-user-override".into()],
            entries,
        }],
        ..ShortenerConfig::builtin().unwrap()
    })
}

#[test]
fn entry_validation_rejects_bad_records_with_specific_reasons() {
    let adapter = PinnedSegmenter;
    let check = |e: &DictionaryEntry| validate_entry(e, &sources(), &adapter);
    assert_eq!(check(&entry("ok", &["mountain"], &["Mtn"])), Ok(()));

    let mut missing = entry("e", &["mountain"], &["Mtn"]);
    missing.source_refs.clear();
    assert_eq!(check(&missing), Err(ValidationReason::MissingProvenance));

    let mut unknown = entry("e", &["mountain"], &["Mtn"]);
    unknown.source_refs = vec!["nowhere".into()];
    assert!(matches!(
        check(&unknown),
        Err(ValidationReason::UnknownSource(_))
    ));

    assert!(matches!(
        check(&entry("e", &["mountain"], &["Mtn", "Mtns"])),
        Err(ValidationReason::NonDecreasingChain(_))
    ));
    assert!(matches!(
        check(&entry("e", &["fall"], &["Fall"])),
        Err(ValidationReason::FormDoesNotShorten(_))
    ));
    assert!(matches!(
        check(&entry("e", &["Mountain"], &["Mtn"])),
        Err(ValidationReason::MatchNotNormalized(_))
    ));
    assert!(matches!(
        check(&entry("e", &["mountain"], &["M 1"])),
        Err(ValidationReason::InvalidForm(_))
    ));

    let mut candidate = entry("e", &["mountain"], &["Mtn"]);
    candidate.status = EntryStatus::Candidate;
    assert_eq!(check(&candidate), Err(ValidationReason::NotApproved));

    let mut exact = entry("e", &["alt"], &["A"]);
    exact.exact = true;
    assert!(matches!(
        check(&exact),
        Err(ValidationReason::Contradictory(_))
    ));

    let mut keep_and_drop = entry("e", &["repeater"], &["Rpt"]);
    keep_and_drop.must_represent = true;
    keep_and_drop.removable_when = vec!["device-type:repeater".into()];
    assert!(matches!(
        check(&keep_and_drop),
        Err(ValidationReason::Contradictory(_))
    ));
}

#[test]
fn pack_parsing_rejects_unknown_fields() {
    let json = r#"{"id":"x","version":"1","schemaVersion":1,"language":"en",
        "sourceRefs":["ridgecast-user-override"],"entries":[{"id":"a","match":["mountain"],
        "forms":["Mtn"],"kind":"feature","tier":2,"priority":1,"mustRepresent":false,
        "allowMechanical":false,"neverShorten":true,"sourceRefs":["ridgecast-user-override"],
        "status":"approved"}]}"#;
    let error = super::dictionary::validate_pack(json, &sources(), &PinnedSegmenter).unwrap_err();
    assert_eq!(error.pack_id, "x");
    assert!(matches!(error.reason, ValidationReason::Parse(_)));
}

#[test]
fn equal_precedence_conflicts_are_errors_not_first_wins() {
    let error = custom(vec![
        entry("a", &["mountain"], &["Mtn"]),
        entry("b", &["mountain"], &["Mnt"]),
    ])
    .unwrap_err();
    assert!(matches!(error.reason, ValidationReason::ConflictsWith(_)));
}

#[test]
fn generated_forms_are_not_matched_again() {
    let shortener = custom(vec![
        entry("a", &["alpha"], &["Bet"]),
        entry("b", &["bet"], &["B"]),
    ])
    .unwrap();
    let path = states(&shortener, "Alpha", &en());
    assert_eq!(path, ["Alpha", "Bet"]);
}

#[test]
fn overrides_replace_or_disable_entries_by_id() {
    let mut config = ShortenerConfig::builtin().unwrap();
    let mut chain = entry("geo.en.mountain", &["mountain"], &["Mtn", "Mt"]);
    chain.requires.language = Some("en".into());
    config.overrides = Overrides {
        disable: vec!["radio.en.repeater".into()],
        replace: vec![chain],
    };
    let overridden = Shortener::new(config).unwrap();
    assert_eq!(
        states(&overridden, "Repeater", &en()).pop().unwrap(),
        "Repeater"
    );
    assert_eq!(
        states(&overridden, "Mountain", &en()),
        ["Mountain", "Mtn", "Mt"]
    );
    // Already-abbreviated input continues the approved chain.
    assert_eq!(states(&overridden, "Mtn", &en()), ["Mtn", "Mt"]);

    let mut unknown = ShortenerConfig::builtin().unwrap();
    unknown.overrides.disable = vec!["no.such.entry".into()];
    assert!(Shortener::new(unknown).is_err());
}

#[test]
fn pack_and_entry_order_do_not_change_anything() {
    let config = ShortenerConfig::builtin().unwrap();
    let mut reversed = config.clone();
    reversed.packs.reverse();
    for pack in &mut reversed.packs {
        pack.entries.reverse();
    }
    let (a, b) = (
        Shortener::new(config).unwrap(),
        Shortener::new(reversed).unwrap(),
    );
    assert_eq!(a.profile_id(), b.profile_id());
    for input in [
        "Olympia North Mountain Repeater Alt 12",
        "Mount Washington Lookout",
        "Portland Heights Tower",
    ] {
        for limit in [30, 15, 8] {
            assert_eq!(
                a.shorten(input, limit, &washington()).unwrap(),
                b.shorten(input, limit, &washington()).unwrap()
            );
        }
    }
}

#[test]
fn shipped_packs_validate_and_cover_every_state() {
    let config = ShortenerConfig::builtin().unwrap();
    assert_eq!(config.packs.len(), BUILTIN_PACKS.len());
    let compiled = shortener().dictionary();
    let states = compiled
        .entries
        .iter()
        .filter(|e| e.id.starts_with("admin.us.state."))
        .count();
    assert_eq!(states, 50);
    assert!(
        compiled
            .entries
            .iter()
            .any(|e| e.id == "admin.us.district.dc")
    );
    let directions = compiled
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Direction)
        .count();
    assert_eq!(directions, 8);
    // Every cited source is in the register.
    let register = sources();
    for id in &compiled.manifest.sources {
        assert!(register.sources.iter().any(|s| &s.id == id), "{id}");
    }
}

/// Every shipped replacement applies in its own context, and only there.
#[test]
fn every_shipped_entry_applies_in_its_declared_context() {
    for entry in &shortener().dictionary().entries {
        let words: Vec<String> = entry
            .match_tokens
            .iter()
            .map(|w| {
                let mut c = w.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect())
                    .unwrap_or_default()
            })
            .collect();
        let input = words.join(" ");
        let requires = &entry.requires;
        let mut options = PrepareOptions::default();
        options.context.language = requires.language.clone();
        options.context.country = requires.country.clone();
        options.context.admin1 = requires.admin1.clone();
        if let Some(kind) = &requires.entity_kind {
            options.context.entities = vec![EntitySpan {
                span: 0..input.len(),
                kind: kind.clone(),
                id: requires.entity_id.clone(),
            }];
        }
        let end = states(shortener(), &input, &options).pop().unwrap();
        if entry.exact {
            assert_eq!(end, input, "{}", entry.id);
            continue;
        }
        assert_eq!(&end, entry.forms.last().unwrap(), "{}", entry.id);
        if requires.specificity() > 0 {
            let bare = states(shortener(), &input, &PrepareOptions::default())
                .pop()
                .unwrap();
            assert_ne!(
                &bare,
                entry.forms.last().unwrap(),
                "{} needs context",
                entry.id
            );
        }
    }
}

// --------------------------------------------------------------- golden data

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Case {
    id: String,
    input: String,
    limit: usize,
    #[serde(default)]
    region: Option<(String, String)>,
    #[serde(default)]
    entity: Option<(String, String, String)>,
    #[serde(default)]
    redundant_tags: Vec<String>,
    #[serde(default)]
    fallback: Option<String>,
    #[serde(default)]
    expect: Option<String>,
    #[serde(default)]
    expect_no_fit: Option<String>,
    #[serde(default)]
    forbid: Vec<String>,
}

fn run_case(case: &Case) -> ShortenResult {
    let mut options = en();
    if let Some((country, admin1)) = &case.region {
        options.context.country = Some(country.clone());
        options.context.admin1 = Some(admin1.clone());
    }
    if let Some((text, kind, id)) = &case.entity {
        options.context.entities = vec![EntitySpan {
            span: span_of(&case.input, text),
            kind: kind.clone(),
            id: Some(id.clone()),
        }];
    }
    options.context.redundant_tags = case.redundant_tags.clone();
    let mode = match case.fallback.as_deref() {
        None | Some("off") => FallbackMode::Off,
        Some("prefix") => FallbackMode::Prefix,
        Some("internal-vowels-then-prefix") => FallbackMode::InternalVowelsThenPrefix,
        Some(other) => panic!("{}: unknown fallback {other}", case.id),
    };
    with_fallback(mode)
        .shorten(&case.input, case.limit, &options)
        .unwrap()
}

fn cases(source: &str) -> Vec<Case> {
    source
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}")))
        .collect()
}

#[test]
fn golden_outputs_are_unchanged() {
    let mut failures = Vec::new();
    for case in cases(include_str!(
        "../../../../tests/fixtures/shortname/golden.jsonl"
    )) {
        let result = run_case(&case);
        let actual = match &result {
            ShortenResult::Fits(f) => format!("fits {:?}", f.text),
            ShortenResult::NoFit(n) => format!("no-fit {:?}", n.last_candidate.text),
        };
        let expected = match (&case.expect, &case.expect_no_fit) {
            (Some(text), None) => format!("fits {text:?}"),
            (None, Some(text)) => format!("no-fit {text:?}"),
            _ => panic!("{}: give exactly one of expect / expectNoFit", case.id),
        };
        if actual != expected {
            failures.push(format!("{}: expected {expected}, got {actual}", case.id));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn forbidden_outcomes_never_appear_on_the_path() {
    for case in cases(include_str!(
        "../../../../tests/fixtures/shortname/forbidden.jsonl"
    )) {
        let result = run_case(&case);
        let trace = result.trace();
        let mut texts: Vec<String> = Vec::new();
        if let ShortenResult::NoFit(n) = &result {
            texts.push(n.last_candidate.text.clone());
        }
        if let Some(text) = result.text() {
            texts.push(text.to_string());
        }
        texts.extend(trace.iter().map(|e| e.after.clone()));
        for text in &texts {
            for forbidden in &case.forbid {
                assert!(
                    !text.contains(forbidden.as_str()),
                    "{}: {forbidden:?} appeared in {text:?}",
                    case.id
                );
            }
        }
    }
}

// ------------------------------------------------------------------- batch

fn item(id: &str, input: &str) -> NamedInput {
    NamedInput {
        id: id.into(),
        input: input.into(),
        options: en(),
    }
}

#[test]
fn batches_report_collisions_without_renaming() {
    let batch = shortener()
        .shorten_all(
            &[
                item("a", "Cedar Mountain"),
                item("b", "Cedar Mtn"),
                item("c", "Ridge 1"),
                item("d", "Ridge 2"),
                item("e", "Ridge 1"),
                item("f", "CEDAR MTN"),
                item("g", "Alt 12"),
            ],
            9,
        )
        .unwrap();
    assert_eq!(
        batch.results["a"].as_ref().unwrap().text(),
        Some("CedarMtn")
    );
    assert_eq!(
        batch.results["b"].as_ref().unwrap().text(),
        Some("Cedar Mtn")
    );
    assert_eq!(
        batch.results["f"].as_ref().unwrap().text(),
        Some("CEDAR MTN")
    );
    let summary: Vec<_> = batch
        .collisions
        .iter()
        .map(|c| {
            (
                c.output_key.as_str(),
                c.comparison,
                c.member_ids.join(","),
                c.kind,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "Ridge 1",
                Comparison::Exact,
                "c,e".to_string(),
                CollisionKind::DuplicateInput
            ),
            (
                "cedar mtn",
                Comparison::Folded,
                "b,f".to_string(),
                CollisionKind::DistinctInputCollision
            ),
        ]
    );

    // Two different names mapped to one short form.
    let batch = shortener()
        .shorten_all(&[item("x", "Cedar Mountain"), item("y", "Cedar  Mtn")], 8)
        .unwrap();
    assert_eq!(batch.collisions.len(), 1);
    assert_eq!(
        batch.collisions[0].kind,
        CollisionKind::DistinctInputCollision
    );

    assert_eq!(
        shortener()
            .shorten_all(&[item("x", "A"), item("x", "B")], 5)
            .unwrap_err(),
        ShortenError::DuplicateId("x".into())
    );
}

// -------------------------------------------------------------- properties

/// xorshift64*: small, seeded, and reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[(self.next() % items.len() as u64) as usize]
    }
}

const PIECES: &[&str] = &[
    "Mountain",
    "North",
    "E",
    "N",
    "Repeater",
    "Alt",
    "ALT",
    "12",
    "1",
    "2",
    "007",
    "1.2",
    "-3",
    "W7ABC-12",
    "Node12",
    "Cedar",
    "Creek",
    "Duwamish",
    "Olympia",
    "Portland",
    "Washington",
    "Mount",
    "PDX",
    "Mtn",
    "CedarCrk",
    "Saltwater",
    "Café",
    "e\u{301}",
    "東京",
    "📡",
    "🇺",
    "🇸",
    "👨‍👩‍👧‍👦",
    "-",
    "(",
    ")",
    ".",
    "/",
    "'",
    "\u{a0}",
    "\u{301}",
    "Rd",
    "Northeast",
    "lake",
];
const GAPS: &[&str] = &[" ", " ", " ", "  ", "\t", "", " \r\n "];

fn random_label(rng: &mut Rng) -> String {
    let words = 1 + rng.next() % 7;
    let mut label = String::new();
    if rng.next().is_multiple_of(6) {
        label.push(' ');
    }
    for index in 0..words {
        if index > 0 {
            label.push_str(rng.pick(GAPS));
        }
        label.push_str(rng.pick(PIECES));
    }
    label
}

/// Exact source tokens (numbers, identifiers, Alt) in order.
fn exact_parts(label: &str) -> Vec<String> {
    let document = super::tokenize::tokenize(label, &PinnedSegmenter);
    let protection = super::protect::protect(&document, &[], &Policy::default().exact_words);
    (0..document.tokens.len())
        .filter(|&t| protection[t].exact)
        .map(|t| document.text(t).to_string())
        .collect()
}

fn contains_in_order(text: &str, parts: &[String]) -> bool {
    let mut rest = text;
    for part in parts {
        match rest.find(part.as_str()) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

#[test]
fn invariants_hold_for_random_labels() {
    const SEED: u64 = 0x5EED_2026_1004;
    let mut rng = Rng(SEED);
    let modes = [
        FallbackMode::Off,
        FallbackMode::Prefix,
        FallbackMode::InternalVowelsThenPrefix,
    ];
    for round in 0..400 {
        let label = random_label(&mut rng);
        let mode = modes[round % modes.len()];
        let shortener = with_fallback(mode);
        let options = if round.is_multiple_of(2) {
            washington()
        } else {
            en()
        };
        let prepared = shortener.prepare(&label, &options).unwrap();
        let exact = exact_parts(&label);

        // The incremental pool walks exactly the naive path.
        let path = prepared.path_texts();
        assert_eq!(
            path,
            prepared.naive_path_texts(),
            "seed {SEED:#x} round {round}: {label:?}"
        );

        let mut previous_trace: Option<Vec<TransformEvent>> = None;
        for limit in (0..=prepared.graphemes()).rev() {
            let result = prepared.fit(limit);
            if let ShortenResult::Fits(fitted) = &result {
                assert!(fitted.graphemes <= limit);
                assert_eq!(PinnedSegmenter.count(&fitted.text), fitted.graphemes);
                assert!(
                    contains_in_order(&fitted.text, &exact),
                    "round {round}: {label:?} -> {:?} lost {exact:?}",
                    fitted.text
                );
                if !label.trim().is_empty() {
                    assert!(!fitted.text.is_empty(), "round {round}: {label:?}");
                }
            }
            // Smaller limits extend the same trace.
            let trace = result.trace().to_vec();
            if let Some(previous) = &previous_trace {
                assert!(trace.len() >= previous.len());
                assert_eq!(&trace[..previous.len()], previous.as_slice());
            }
            previous_trace = Some(trace);
            // Determinism across fresh preparations.
            if limit.is_multiple_of(5) {
                assert_eq!(shortener.shorten(&label, limit, &options).unwrap(), result);
            }
        }
        if let Some((_, last)) = path.last() {
            assert!(contains_in_order(last, &exact));
        }
    }
}

#[test]
fn a_long_label_terminates_and_counts_correctly() {
    let label: String = (0..3000)
        .map(|i| ["Cedar", "12", "N", "Mountain", "Alt"][i % 5])
        .collect::<Vec<_>>()
        .join(" ");
    assert!(label.len() <= MAX_INPUT_UTF16_UNITS);
    let fallback = with_fallback(FallbackMode::Prefix);
    let ShortenResult::NoFit(not) = fallback.shorten(&label, 10, &en()).unwrap() else {
        panic!("cannot fit ten");
    };
    assert_eq!(
        PinnedSegmenter.count(&not.last_candidate.text),
        not.last_candidate.graphemes
    );
    assert!(not.trace.len() < label.len());
}

// --------------------------------------------------------------- callsigns

#[test]
fn every_callsign_variation_is_one_protected_token() {
    for &callsign in super::callsign::VARIATIONS {
        let label = format!("Ridge {callsign} Hill");
        let document = super::tokenize::tokenize(&label, &PinnedSegmenter);
        let protection = super::protect::protect(&document, &[], &Policy::default().exact_words);
        let found: Vec<_> = (0..document.tokens.len())
            .filter(|&t| protection[t].callsign)
            .map(|t| document.text(t))
            .collect();
        assert_eq!(found, [callsign], "{label:?}");
    }
}

#[test]
fn callsigns_survive_every_policy_and_keep_their_separators() {
    for &callsign in super::callsign::VARIATIONS {
        for mode in [
            FallbackMode::Off,
            FallbackMode::Prefix,
            FallbackMode::InternalVowelsThenPrefix,
        ] {
            let label = format!("Cedar Mountain {callsign} Repeater 12");
            for state in states(&with_fallback(mode), &label, &en()) {
                assert!(
                    state.contains(&format!(" {callsign} ")),
                    "{mode:?}: {callsign:?} lost its separators in {state:?}"
                );
            }
        }
        // Next to a number or numeric punctuation, the space stays too.
        let label = format!("{callsign} 12");
        assert_eq!(states(shortener(), &label, &en()).pop().unwrap(), label);
        let label = format!("{callsign} / P");
        let last = states(shortener(), &label, &en()).pop().unwrap();
        assert!(last.starts_with(&format!("{callsign} /")), "{last:?}");
    }
}
