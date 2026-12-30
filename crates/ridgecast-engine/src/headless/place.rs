//! Turning a US street address into coordinates.
//!
//! RidgeCast geocodes street addresses, through the US Census locator, plus a
//! table of US state centres. It does **not** resolve city names, landmarks or
//! businesses. The calling agent resolves place names such as "the Fred Meyer
//! in Ballard" using its own sources.
//!
//! That division is deliberate rather than a gap. A geocoder inside RidgeCast
//! would be one more outbound service to cache, rate-limit and document, to do a
//! job the caller is usually better placed to do — and the caller can ask the
//! person to confirm, which this layer cannot.
//!
//! What this module will not do is guess. A plausible wrong coordinate is the
//! worst possible answer here: every prediction downstream would be confidently
//! about the wrong place, and nothing in the output would reveal it. An
//! unresolved name comes back as unresolved, with advice.

use crate::amateur::{GeocodeOutcome, LocationMatch};

/// One candidate location.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PlaceCandidate {
    /// What the geocoder matched, which may be normalised from the query.
    pub label: String,
    /// Which source answered.
    pub source: String,
    pub lat: f64,
    pub lon: f64,
}

impl From<LocationMatch> for PlaceCandidate {
    fn from(value: LocationMatch) -> Self {
        Self {
            label: value.label,
            source: value.description,
            lat: value.lat,
            lon: value.lon,
        }
    }
}

/// What a place lookup produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PlaceResolution {
    pub query: String,
    pub resolved: bool,
    /// Candidates, best first. More than one means the caller should confirm
    /// which was meant rather than picking for the person.
    pub candidates: Vec<PlaceCandidate>,
    /// What to do next. Present whether or not the lookup succeeded.
    pub guidance: String,
    /// Set only when something is genuinely wrong — the geocoding service could
    /// not be reached. A caller should pass this to `report_limitation`.
    ///
    /// A name that simply is not a street address does **not** set this: that is
    /// the expected answer, and logging it would bury the real findings under
    /// dozens of identical entries.
    pub limitation: Option<String>,
}

/// Looks up `query` against the sources RidgeCast has.
///
/// Tries a US state abbreviation first (offline and instant), then the Census
/// address locator. Anything else comes back unresolved, for the caller to
/// resolve itself.
///
/// Never returns `Err`: failure is expressed as `resolved: false` plus guidance. The Census
/// lookup is a blocking HTTP request, so call this from a worker, not the UI thread.
/// Offline, the locator is never contacted: the query is an address someone
/// typed, and sending it to a remote service is exactly what offline promises
/// not to do.
pub fn resolve_place(query: &str, access: super::NetworkAccess) -> PlaceResolution {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return PlaceResolution {
            query: query.to_string(),
            resolved: false,
            candidates: Vec::new(),
            guidance: "Give a place to look up.".to_string(),
            limitation: None,
        };
    }

    // A two-letter token is a state abbreviation, which resolves to a state
    // centre. Useful for orientation, useless for siting a radio, so the guidance
    // says as much.
    if trimmed.len() == 2
        && trimmed
            .chars()
            .all(|character| character.is_ascii_alphabetic())
        && let Some(state) = crate::amateur::get_state_location(trimmed)
    {
        return PlaceResolution {
            query: trimmed.to_string(),
            resolved: true,
            candidates: vec![state.into()],
            guidance: "This is the geographic centre of the state, accurate to hundreds of \
 kilometres. It is only useful for orienting a map, never for siting a \
 radio or evaluating a path."
                .to_string(),
            limitation: None,
        };
    }

    if access == super::NetworkAccess::Offline {
        return PlaceResolution {
            query: trimmed.to_string(),
            resolved: false,
            candidates: Vec::new(),
            guidance: "This server is running offline, so the address was not sent to the \
                       Census locator. Supply coordinates directly, saying where they came from, \
                       and have the person confirm them before running anything long."
                .to_string(),
            // Offline was the operator's choice, not a gap in RidgeCast.
            limitation: None,
        };
    }

    from_outcome(trimmed, crate::amateur::geocode_one_line_detailed(trimmed))
}

/// Maps a geocoder outcome onto a resolution.
///
/// Separate from [`resolve_place`] so the branches can be tested without reaching
/// the network — the alternative was a second copy of this mapping in the tests,
/// which is how production and test behaviour drift apart.
fn from_outcome(query: &str, outcome: GeocodeOutcome) -> PlaceResolution {
    match outcome {
        GeocodeOutcome::Matched(matches) => {
            let candidates: Vec<PlaceCandidate> = matches.into_iter().map(Into::into).collect();
            let guidance = if candidates.len() == 1 {
                "One address matched. Check the returned label is the place that was meant \
                 before relying on it."
                    .to_string()
            } else {
                format!(
                    "{} addresses matched. Ask which was meant rather than choosing one, since \
                     every prediction downstream depends on it.",
                    candidates.len()
                )
            };
            PlaceResolution {
                query: query.to_string(),
                resolved: true,
                candidates,
                guidance,
                limitation: None,
            }
        }
        GeocodeOutcome::NoMatch => PlaceResolution {
            query: query.to_string(),
            resolved: false,
            candidates: Vec::new(),
            guidance: format!(
                "{query:?} is not a US street address the Census locator knows, which is the \
                 expected answer for a city, a landmark or a business name. Resolving those is \
                 your job, not RidgeCast's: find the coordinates yourself, say where you got \
                 them, and have the person confirm the location before running anything long. \
                 Do not substitute a nearby guess silently — every prediction would then be \
                 confidently about the wrong place. This is not a gap worth reporting."
            ),
            // Deliberately none: see the field's documentation.
            limitation: None,
        },
        GeocodeOutcome::Unreachable(reason) => PlaceResolution {
            query: query.to_string(),
            resolved: false,
            candidates: Vec::new(),
            guidance: format!(
                "The address geocoder could not be reached ({reason}), so even a street address \
                 cannot be resolved right now. Supply coordinates directly, or retry later."
            ),
            limitation: Some(format!(
                "The Census address geocoder was unreachable while resolving {query:?}: {reason}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::NetworkAccess;

    #[test]
    fn offline_an_address_is_not_sent_anywhere_and_is_not_a_gap() {
        let resolution = resolve_place(
            "1600 Pennsylvania Ave NW, Washington DC",
            NetworkAccess::Offline,
        );
        assert!(!resolution.resolved);
        assert!(resolution.candidates.is_empty());
        assert!(
            resolution.guidance.contains("offline"),
            "{}",
            resolution.guidance
        );
        assert!(resolution.limitation.is_none());
    }

    #[test]
    fn an_empty_query_asks_for_one_without_calling_out() {
        let resolution = resolve_place(" ", NetworkAccess::Offline);
        assert!(!resolution.resolved);
        assert!(resolution.candidates.is_empty());
        // Nothing was attempted, so nothing is worth logging as a gap.
        assert!(resolution.limitation.is_none());
    }

    #[test]
    fn a_state_abbreviation_resolves_but_says_it_is_too_coarse_to_use() {
        let resolution = resolve_place("WA", NetworkAccess::Offline);
        assert!(resolution.resolved);
        assert_eq!(resolution.candidates.len(), 1);
        assert!(
            resolution.guidance.contains("never"),
            "{}",
            resolution.guidance
        );
        assert!(resolution.limitation.is_none());
        let candidate = &resolution.candidates[0];
        // Roughly central Washington.
        assert!((candidate.lat - 47.4).abs() < 1.0, "{}", candidate.lat);
        assert!((candidate.lon + 121.5).abs() < 1.0, "{}", candidate.lon);
    }

    #[test]
    fn a_lowercase_state_abbreviation_still_resolves() {
        assert!(resolve_place("wa", NetworkAccess::Offline).resolved);
    }

    #[test]
    fn a_two_letter_non_state_is_not_treated_as_a_state() {
        let resolution = resolve_place("ZZ", NetworkAccess::Offline);
        assert!(
            resolution
                .candidates
                .iter()
                .all(|candidate| candidate.source != "State Center")
        );
    }

    /// The division of responsibility this module exists to express: a business
    /// name is the caller's problem, and saying so is not a bug report.
    #[test]
    fn a_name_that_is_not_an_address_is_not_logged_as_a_gap() {
        let resolution = from_outcome("Fred Meyer in Ballard, Seattle", GeocodeOutcome::NoMatch);
        assert!(!resolution.resolved);
        assert!(
            resolution.limitation.is_none(),
            "an ordinary non-address must not fill the limitation log"
        );
        assert!(
            resolution.guidance.contains("your job"),
            "{}",
            resolution.guidance
        );
        assert!(
            resolution.guidance.contains("not a gap worth reporting"),
            "{}",
            resolution.guidance
        );
    }

    #[test]
    fn a_guess_is_never_offered_in_place_of_a_real_answer() {
        let resolution = from_outcome("Somewhere vague", GeocodeOutcome::NoMatch);
        assert!(resolution.candidates.is_empty());
        assert!(
            resolution.guidance.contains("Do not substitute"),
            "{}",
            resolution.guidance
        );
    }

    /// A service outage is a different matter: the caller's whole approach has
    /// stopped working, and that is worth recording.
    #[test]
    fn an_unreachable_geocoder_is_logged_as_a_gap() {
        let resolution = from_outcome(
            "1600 Pennsylvania Ave NW, Washington DC",
            GeocodeOutcome::Unreachable("connection timed out".to_string()),
        );
        assert!(!resolution.resolved);
        let limitation = resolution.limitation.expect("an outage is worth reporting");
        assert!(limitation.contains("unreachable"), "{limitation}");
        assert!(limitation.contains("timed out"), "{limitation}");
    }

    #[test]
    fn a_single_match_asks_for_the_label_to_be_checked() {
        let resolution = from_outcome(
            "1600 Pennsylvania Ave NW",
            GeocodeOutcome::Matched(vec![LocationMatch {
                label: "1600 PENNSYLVANIA AVE NW, WASHINGTON, DC, 20500".to_string(),
                description: "Census Geocoder".to_string(),
                lat: 38.8977,
                lon: -77.0365,
                zoom: Some(15.0),
            }]),
        );
        assert!(resolution.resolved);
        assert_eq!(resolution.candidates.len(), 1);
        assert!(
            resolution.guidance.contains("Check"),
            "{}",
            resolution.guidance
        );
    }

    #[test]
    fn several_matches_ask_which_was_meant_rather_than_choosing() {
        let matched = GeocodeOutcome::Matched(vec![
            LocationMatch {
                label: "100 MAIN ST, ALPHA, WA".to_string(),
                description: "Census Geocoder".to_string(),
                lat: 47.1,
                lon: -122.1,
                zoom: None,
            },
            LocationMatch {
                label: "100 MAIN ST, BRAVO, WA".to_string(),
                description: "Census Geocoder".to_string(),
                lat: 47.2,
                lon: -122.2,
                zoom: None,
            },
        ]);
        let resolution = from_outcome("100 Main St", matched);
        assert!(resolution.resolved);
        assert_eq!(resolution.candidates.len(), 2);
        assert!(
            resolution.guidance.contains("Ask which was meant"),
            "{}",
            resolution.guidance
        );
    }
}
