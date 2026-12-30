//! Census one-line address geocoding.

use super::models::{AdvancedSearchQuery, LocationMatch};
use crate::engine::download_tracker;

/// Joins the street/city/state/zip search fields into one line and sends it to the Census
/// geocoder. Blocking network call.
pub(super) fn geocode_external_census(query: &AdvancedSearchQuery) -> Vec<LocationMatch> {
    let oneline = [
        query.address.trim(),
        query.city.trim(),
        query.state.trim(),
        query.zip.trim(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    match geocode_one_line_with_admission(&oneline, || download_tracker::begin_download().is_some())
    {
        GeocodeOutcome::Matched(matches) => matches,
        GeocodeOutcome::NoMatch | GeocodeOutcome::Unreachable(_) => Vec::new(),
    }
}

/// What a Census address lookup found.
///
/// "No match" and "could not reach the service" are kept apart on purpose. The
/// first is the ordinary answer for anything that is not a street address and
/// needs no comment; the second means a caller's whole approach just stopped
/// working, and collapsing them into an empty list hides that.
#[derive(Debug, Clone, PartialEq)]
pub enum GeocodeOutcome {
    /// At least one address matched.
    Matched(Vec<LocationMatch>),
    /// The service answered and knows of no such address. Expected for a city,
    /// a landmark or a business: the Census locator indexes street addresses
    /// only.
    NoMatch,
    /// The service could not be reached, or answered with something unreadable.
    Unreachable(String),
}

/// Looks up a free-form US street address with the Census geocoder.
///
/// Address-level only. A city name, landmark or business name is a [`NoMatch`],
/// which is a limit of the data source rather than a fault.
///
/// Network-bound and blocking, with a short timeout.
///
/// [`NoMatch`]: GeocodeOutcome::NoMatch
pub fn geocode_one_line_detailed(address: &str) -> GeocodeOutcome {
    geocode_one_line_with_admission(address, || true)
}

fn geocode_one_line_with_admission(address: &str, admit: impl FnOnce() -> bool) -> GeocodeOutcome {
    let mut results = Vec::new();
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return GeocodeOutcome::NoMatch;
    }

    let client = match reqwest::blocking::Client::builder()
        .user_agent("RidgeCast/0.1 Location search")
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!("could not build an HTTP client: {error}"));
        }
    };

    let url = "https://geocoding.geo.census.gov/geocoder/locations/onelineaddress";
    let query_params = [
        ("address", trimmed),
        ("benchmark", "Public_AR_Current"),
        ("format", "json"),
    ];

    #[derive(serde::Deserialize)]
    struct CensusResponse {
        result: Option<CensusResult>,
    }
    #[derive(serde::Deserialize)]
    struct CensusResult {
        #[serde(rename = "addressMatches")]
        address_matches: Option<Vec<CensusMatch>>,
    }
    #[derive(serde::Deserialize)]
    struct CensusMatch {
        #[serde(rename = "matchedAddress")]
        matched_address: String,
        coordinates: CensusCoords,
    }
    #[derive(serde::Deserialize)]
    struct CensusCoords {
        x: f64,
        y: f64,
    }

    let request = client.get(url).query(&query_params);
    if !admit() {
        return GeocodeOutcome::NoMatch;
    }
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!(
                "could not reach the Census geocoder: {error}"
            ));
        }
    };
    let json = match response.json::<CensusResponse>() {
        Ok(json) => json,
        Err(error) => {
            return GeocodeOutcome::Unreachable(format!(
                "the Census geocoder returned something unreadable: {error}"
            ));
        }
    };
    if let Some(res) = json.result
        && let Some(matches) = res.address_matches
    {
        for m in matches {
            results.push(LocationMatch {
                label: m.matched_address,
                description: "Census Geocoder".to_string(),
                lat: m.coordinates.y,
                lon: m.coordinates.x,
                zoom: Some(16.0),
            });
        }
    }

    if results.is_empty() {
        GeocodeOutcome::NoMatch
    } else {
        GeocodeOutcome::Matched(results)
    }
}

/// Matches only, for callers that treat "no match" and "unreachable" alike.
pub fn geocode_one_line(address: &str) -> Vec<LocationMatch> {
    match geocode_one_line_detailed(address) {
        GeocodeOutcome::Matched(matches) => matches,
        GeocodeOutcome::NoMatch | GeocodeOutcome::Unreachable(_) => Vec::new(),
    }
}
