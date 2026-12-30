//! Regex-based omni-search classification, single-line address parsing,
//! entity-aware zoom heuristics, and network-node proximity ranking.

use super::address::parse_full_address;
use super::county::lookup_state;
use super::models::{AdvancedSearchQuery, LocationMatch, SearchResult};
use regex::Regex;
use std::sync::OnceLock;

/// Classified intent for an omni-search query.
#[derive(Clone, Debug, PartialEq)]
pub enum OmniIntent {
    Coordinates {
        lat: f64,
        lon: f64,
        zoom: f64,
    },
    Callsign {
        query: String,
        base_callsign: String,
    },
    County {
        name: String,
        state_code: Option<String>,
    },
    Mountain {
        query: String,
        state_filter: Option<String>,
    },
    Address {
        query: String,
    },
}

const STREET_SUFFIXES: &[&str] = &[
    "ave",
    "avenue",
    "st",
    "street",
    "rd",
    "road",
    "blvd",
    "boulevard",
    "dr",
    "drive",
    "ln",
    "lane",
    "way",
    "ct",
    "court",
    "pl",
    "place",
    "cir",
    "circle",
    "hwy",
    "highway",
    "pkwy",
    "parkway",
    "trl",
    "trail",
    "ter",
    "terrace",
    "loop",
    "path",
    "run",
    "row",
];

fn normalize_callsign_text(input: &str) -> String {
    input
        .trim()
        .replace("0\u{338}", "0")
        .replace("0\u{337}", "0")
        .replace("O\u{338}", "0")
        .replace("O\u{337}", "0")
        .replace("o\u{338}", "0")
        .replace("o\u{337}", "0")
        .replace(['Ø', 'ø', '∅', '⌀'], "0")
        .to_ascii_uppercase()
}

fn callsign_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:[A-Z0-9]{1,4}/)?(?P<base>(?:[A-Z]{1,2}|[0-9][A-Z]{1,2}|[A-Z][0-9][A-Z])[0-9](?:[A-Z]{1,4}|[A-Z]{0,3}\*))(?:/[A-Z0-9]{1,4})?(?:-(?:[0-9]|1[0-5]))?$",
        )
        .expect("callsign regex is valid")
    })
}

fn county_of_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^county\s+of\s+(?P<name>[A-Za-z][A-Za-z .'\-]{0,60}?)(?:\s*,\s*(?P<state_comma>[A-Za-z]{2}|[A-Za-z][A-Za-z ]{2,20}))?$",
        )
        .expect("county-of regex is valid")
    })
}

fn county_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?P<name>[A-Za-z][A-Za-z .'\-]{0,60}?)\s+(?P<kind>County|Co\.?|Parish|Borough|Census\s+Area|Municipality|Municipio)(?:\s*,\s*(?P<state_comma>[A-Za-z]{2}|[A-Za-z][A-Za-z ]{2,20})|\s+(?P<state_space>[A-Za-z]{2}))?$",
        )
        .expect("county regex is valid")
    })
}

fn mountain_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:mount|mt\.?|mountain|mtn\.?|peak|pk\.?|summit|butte|volcano|baldy|knob|crag|spire|dome|hill|ridge|bluff|knoll|mesa)\b",
        )
        .expect("mountain regex is valid")
    })
}

fn zip_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{5}(?:-\d{4})?\b").expect("zip regex is valid"))
}

fn trailing_state_zip_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<head>.+?),\s*(?P<state>[A-Za-z]{2}|[A-Za-z][A-Za-z ]{2,20})(?:\s+(?P<zip>\d{5}(?:-\d{4})?))?$")
            .expect("trailing state/zip regex is valid")
    })
}

/// Matches a single DD, DMM, or DMS coordinate value.
const COORD_NUM: &str = r"(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)";

fn single_coord_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?xi)
            ^
            (?:(?P<pre_h>[NSEW])\s*)?
            (?P<sign>[+-])?\s*
            (?P<deg>{COORD_NUM})
            (?:
                \s*(?:°|d|:)\s*(?P<min>{COORD_NUM})
                (?:
                    \s*(?:'|m|:)\s*(?P<sec>{COORD_NUM})\s*(?:"|s)?
                    | \s*(?:'|m)?
                )
                | \s*(?:°|d)?
            )
            (?:\s*(?P<post_h>[NSEW]))?
            $
            "#
        );
        Regex::new(&pattern).expect("single coordinate regex is valid")
    })
}

fn normalize_coord_text(input: &str) -> String {
    input
        .replace(['″', '”', '“'], "\"")
        .replace(['′', '’', '‘', 'ʹ'], "'")
        .replace(['º', '˚'], "°")
        .replace('−', "-")
        .replace("''", "\"")
}

#[derive(Clone, Copy)]
struct ParsedPart {
    value: f64,
    hemi: Option<char>,
    decimals: usize,
    has_min: bool,
    has_sec: bool,
    has_marker: bool,
}

fn parse_coord_part(raw: &str) -> Option<ParsedPart> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let caps = single_coord_regex().captures(s)?;
    let pre_h = caps
        .name("pre_h")
        .and_then(|m| m.as_str().chars().next())
        .map(|c| c.to_ascii_uppercase());
    let post_h = caps
        .name("post_h")
        .and_then(|m| m.as_str().chars().next())
        .map(|c| c.to_ascii_uppercase());
    if pre_h.is_some() && post_h.is_some() {
        return None;
    }
    let hemi = pre_h.or(post_h);
    let sign = caps.name("sign").map(|m| m.as_str());
    if let (Some(sgn), Some(h)) = (sign, hemi) {
        let neg = sgn == "-";
        let hemi_neg = matches!(h, 'S' | 'W');
        if neg != hemi_neg {
            return None;
        }
    }

    let deg_str = caps.name("deg")?.as_str();
    let min_str = caps.name("min").map(|m| m.as_str());
    let sec_str = caps.name("sec").map(|m| m.as_str());

    if min_str.is_some() && deg_str.contains('.') {
        return None;
    }
    if sec_str.is_some() && min_str.is_some_and(|m| m.contains('.')) {
        return None;
    }

    let deg = deg_str.parse::<f64>().ok()?;
    let min = min_str
        .map(str::parse::<f64>)
        .transpose()
        .ok()?
        .unwrap_or(0.0);
    let sec = sec_str
        .map(str::parse::<f64>)
        .transpose()
        .ok()?
        .unwrap_or(0.0);
    if !deg.is_finite() || !min.is_finite() || !sec.is_finite() {
        return None;
    }
    if !(0.0..60.0).contains(&min) || !(0.0..60.0).contains(&sec) {
        return None;
    }

    let abs_val = deg + min / 60.0 + sec / 3600.0;
    let is_neg = sign == Some("-") || hemi.is_some_and(|h| matches!(h, 'S' | 'W'));
    let value = if is_neg { -abs_val } else { abs_val };

    let last_str = sec_str.or(min_str).unwrap_or(deg_str);
    let decimals = last_str.split_once('.').map_or(0, |(_, frac)| frac.len());
    let has_marker = hemi.is_some()
        || sign.is_some()
        || deg_str.contains('.')
        || min_str.is_some()
        || sec_str.is_some()
        || s.contains(['°', '\'', '"', ':']);

    Some(ParsedPart {
        value,
        hemi,
        decimals,
        has_min: min_str.is_some(),
        has_sec: sec_str.is_some(),
        has_marker,
    })
}

fn resolve_coord_pair(p1: ParsedPart, p2: ParsedPart, has_delim: bool) -> Option<(f64, f64, f64)> {
    // Require at least one explicit coordinate marker so plain integer pairs like
    // "12 34" never masquerade as coordinates.
    if !(has_delim || p1.has_marker || p2.has_marker) {
        return None;
    }
    let is_lat = |h: char| matches!(h, 'N' | 'S');
    let is_lon = |h: char| matches!(h, 'E' | 'W');
    if let (Some(h1), Some(h2)) = (p1.hemi, p2.hemi)
        && is_lat(h1) == is_lat(h2)
    {
        return None;
    }
    let swap = p1.hemi.is_some_and(is_lon) || p2.hemi.is_some_and(is_lat);
    let (lat, lon) = if swap {
        (p2.value, p1.value)
    } else {
        (p1.value, p2.value)
    };
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }

    let zoom = zoom_from_parts(p1, p2);
    Some((lat, lon, zoom))
}

fn zoom_from_parts(p1: ParsedPart, p2: ParsedPart) -> f64 {
    if p1.has_sec || p2.has_sec {
        return 15.5;
    }
    if p1.has_min || p2.has_min {
        return if p1.decimals > 0 || p2.decimals > 0 {
            14.5
        } else {
            13.0
        };
    }
    match p1.decimals.max(p2.decimals) {
        4.. => 15.5,
        3 => 14.5,
        2 => 13.0,
        1 => 11.5,
        _ => 9.0,
    }
}

/// Parses a strict coordinate pair (DD, DMM, or DMS) and returns `(lat, lon, zoom)`.
pub fn parse_strict_coordinates(input: &str) -> Option<(f64, f64, f64)> {
    let norm = normalize_coord_text(input);
    let mut s = norm.trim();
    while (s.starts_with('(') && s.ends_with(')')) || (s.starts_with('[') && s.ends_with(']')) {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return None;
    }

    for delim in [',', ';'] {
        if let Some((left, right)) = s.split_once(delim)
            && !right.contains(delim)
            && let (Some(p1), Some(p2)) = (parse_coord_part(left), parse_coord_part(right))
        {
            return resolve_coord_pair(p1, p2, true);
        }
    }

    // Try every whitespace split so DMS/DMM pairs separated by spaces parse cleanly.
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            let left = s[..idx].trim();
            let right = s[idx..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && let (Some(p1), Some(p2)) = (parse_coord_part(left), parse_coord_part(right))
                && let Some(res) = resolve_coord_pair(p1, p2, false)
            {
                return Some(res);
            }
        }
    }
    None
}

/// Computes a precision-appropriate map zoom level for a coordinate input string.
pub fn coordinate_zoom_for_input(input: &str) -> f64 {
    parse_strict_coordinates(input).map_or(15.5, |(_, _, zoom)| zoom)
}

/// Returns `true` if `input` matches the amateur callsign pattern (including
/// optional wildcards, portable prefix/suffix, and APRS SSID).
pub fn looks_like_callsign(input: &str) -> bool {
    let normalized = normalize_callsign_text(input);
    !normalized.is_empty() && callsign_regex().is_match(&normalized)
}

/// Classifies an omni-search query using regex precedence:
/// coordinates → callsign → county → mountain/summit → address fallback.
pub fn classify_omni_query(input: &str) -> Option<OmniIntent> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Coordinates
    if let Some((lat, lon, zoom)) = parse_strict_coordinates(trimmed) {
        return Some(OmniIntent::Coordinates { lat, lon, zoom });
    }

    // 2. Amateur radio callsign (variable-length prefix/suffix around digit)
    let normalized_cs = normalize_callsign_text(trimmed);
    if let Some(caps) = callsign_regex().captures(&normalized_cs)
        && let Some(base) = caps.name("base")
    {
        return Some(OmniIntent::Callsign {
            query: normalized_cs.clone(),
            base_callsign: base.as_str().to_string(),
        });
    }

    let starts_with_digit = trimmed.chars().next().is_some_and(|c| c.is_ascii_digit());

    // 3. County (reject strings starting with a digit like "123 County Rd")
    if !starts_with_digit {
        if let Some(caps) = county_of_regex().captures(trimmed) {
            let name = caps.name("name")?.as_str().trim().to_string();
            let state_code = if let Some(st) = caps.name("state_comma") {
                Some(lookup_state(st.as_str())?.0.to_string())
            } else {
                None
            };
            if !name.is_empty() {
                return Some(OmniIntent::County { name, state_code });
            }
        }
        if let Some(caps) = county_regex().captures(trimmed) {
            let raw_name = caps.name("name")?.as_str().trim();
            let state_code = if let Some(st) = caps.name("state_comma") {
                Some(lookup_state(st.as_str())?.0.to_string())
            } else if let Some(st) = caps.name("state_space") {
                // Space-separated 2-letter suffix must be a real U.S. state code
                // so "King County Rd" or "King County Park" does not match.
                Some(lookup_state(st.as_str())?.0.to_string())
            } else {
                None
            };
            if !raw_name.is_empty() {
                return Some(OmniIntent::County {
                    name: raw_name.to_string(),
                    state_code,
                });
            }
        }
    }

    // 4. Mountain / summit (reject leading digits, ZIPs, and trailing street suffixes)
    if !starts_with_digit && !zip_regex().is_match(trimmed) {
        let (candidate, state_filter) = if let Some((left, right)) = trimmed.rsplit_once(',')
            && let Some((_, state_name, _)) = lookup_state(right)
        {
            (left.trim(), Some(state_name.to_string()))
        } else {
            (trimmed, None)
        };
        let ends_with_street_suffix = [candidate.split(',').next().unwrap_or(candidate), candidate]
            .into_iter()
            .any(|segment| {
                segment
                    .split_whitespace()
                    .last()
                    .map(|w| {
                        w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                            .to_ascii_lowercase()
                    })
                    .as_deref()
                    .is_some_and(|w| STREET_SUFFIXES.contains(&w))
            });
        if !ends_with_street_suffix && mountain_regex().is_match(candidate) {
            return Some(OmniIntent::Mountain {
                query: candidate.to_string(),
                state_filter,
            });
        }
    }

    // 5. Fallback: single-line address / city / ZIP / state / node lookup
    Some(OmniIntent::Address {
        query: trimmed.to_string(),
    })
}

/// Parses a single-line address, city/state, ZIP, or state input into an `AdvancedSearchQuery`.
pub fn parse_single_line_address(input: &str) -> AdvancedSearchQuery {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return AdvancedSearchQuery::default();
    }

    // Pure 5-digit ZIP
    if trimmed.len() == 5 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return AdvancedSearchQuery {
            zip: trimmed.to_string(),
            ..Default::default()
        };
    }

    // Pure state code or full state name
    if let Some((code, _, _)) = lookup_state(trimmed) {
        return AdvancedSearchQuery {
            state: code.to_string(),
            ..Default::default()
        };
    }

    // Full US address ending in "ST 12345"
    if let Some(parsed) = parse_full_address(trimmed) {
        return AdvancedSearchQuery {
            address: parsed.street,
            city: parsed.city,
            state: parsed.state,
            zip: parsed.zip,
            ..Default::default()
        };
    }

    // Trailing ", ST" or ", ST ZIP"
    if let Some(caps) = trailing_state_zip_regex().captures(trimmed)
        && let Some(state_match) = caps.name("state")
        && let Some((code, _, _)) = lookup_state(state_match.as_str())
    {
        let head = caps.name("head").map_or("", |m| m.as_str()).trim();
        let zip = caps
            .name("zip")
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if let Some((street, city)) = head.rsplit_once(',') {
            return AdvancedSearchQuery {
                address: street.trim().to_string(),
                city: city.trim().to_string(),
                state: code.to_string(),
                zip,
                ..Default::default()
            };
        }
        let looks_like_street = head.chars().next().is_some_and(|c| c.is_ascii_digit())
            || head.split_whitespace().last().is_some_and(|w| {
                let clean = w
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_ascii_lowercase();
                STREET_SUFFIXES.contains(&clean.as_str())
            });
        return if looks_like_street {
            AdvancedSearchQuery {
                address: head.to_string(),
                state: code.to_string(),
                zip,
                ..Default::default()
            }
        } else {
            AdvancedSearchQuery {
                city: head.to_string(),
                state: code.to_string(),
                zip,
                ..Default::default()
            }
        };
    }

    // Free-form single line without state
    AdvancedSearchQuery {
        address: trimmed.to_string(),
        ..Default::default()
    }
}

/// Entity-aware zoom level for a mountain peak based on elevation (meters).
pub fn peak_zoom_for_elevation(elevation_m: Option<i32>) -> f64 {
    match elevation_m {
        Some(elev) if elev >= 2_500 => 12.0,
        Some(elev) if elev >= 800 => 13.0,
        Some(_) => 13.5,
        None => 13.0,
    }
}

/// Entity-aware zoom level for an amateur radio license based on geocode quality.
pub fn ham_zoom_for_quality(quality: &str) -> f64 {
    let lower = quality.to_ascii_lowercase();
    if lower.contains("zip-prefix") {
        10.5
    } else if lower.contains("zip") {
        12.5
    } else {
        15.5
    }
}

/// Entity-aware zoom level for a network node based on distance to its nearest neighbor.
pub fn node_zoom(nearest_neighbor_m: Option<f64>) -> f64 {
    match nearest_neighbor_m {
        Some(dist) if dist <= 15_000.0 => 14.0,
        _ => 13.5,
    }
}

/// Entity-aware zoom level for a generic location match.
pub fn location_zoom_for_result(loc: &LocationMatch) -> f64 {
    loc.zoom.unwrap_or(15.5)
}

/// Sorts search results so exact callsigns appear first, geocoded records precede
/// ungeocoded ones, and matches closest to `reference_points` come first.
pub fn rank_results_by_proximity(
    results: &mut [SearchResult],
    reference_points: &[(f64, f64)],
    exact_callsign: Option<&str>,
) {
    let exact_upper = exact_callsign
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);

    results.sort_by(|a, b| {
        // 1. Exact callsign match first (when searching for a specific callsign).
        let a_exact = exact_upper.as_deref().is_some_and(
            |cs| matches!(a, SearchResult::Ham(h) if h.callsign.eq_ignore_ascii_case(cs)),
        );
        let b_exact = exact_upper.as_deref().is_some_and(
            |cs| matches!(b, SearchResult::Ham(h) if h.callsign.eq_ignore_ascii_case(cs)),
        );
        b_exact
            .cmp(&a_exact)
            .then_with(|| {
                // 2. Geocoded results ahead of ungeocoded ones.
                let a_has = a.coords().is_some();
                let b_has = b.coords().is_some();
                b_has.cmp(&a_has)
            })
            .then_with(|| {
                // 3. Nearest distance to reference points (network nodes).
                let da = a
                    .nearest_reference_distance_m(reference_points)
                    .unwrap_or(f64::INFINITY);
                let db = b
                    .nearest_reference_distance_m(reference_points)
                    .unwrap_or(f64::INFINITY);
                da.total_cmp(&db)
            })
    });
}
