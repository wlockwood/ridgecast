use crate::engine::terrain::haversine_distance_m;
use flate2::read::GzDecoder;
use serde::{Deserialize, Deserializer};
use std::sync::{Arc, OnceLock};
use walkers::Position;

const SUMMITS: &[u8] = include_bytes!("../../../../resources/peaks/us-summits.csv.gz");
static CATALOG: OnceLock<Result<Vec<Peak>, String>> = OnceLock::new();

#[derive(Deserialize)]
pub(crate) struct Peak {
    pub name: String,
    pub county: String,
    pub state: String,
    pub latitude: f64,
    pub longitude: f64,
    pub elevation_m: Option<i32>,
    #[serde(rename = "aliases", deserialize_with = "alias_words")]
    names: Vec<Vec<String>>,
}

impl Peak {
    #[cfg(test)]
    pub(crate) fn position(&self) -> Position {
        Position::new(self.longitude, self.latitude)
    }

    pub(crate) fn to_peak_match(&self) -> crate::amateur::PeakMatch {
        crate::amateur::PeakMatch {
            name: self.name.clone(),
            county: self.county.clone(),
            state: self.state.clone(),
            lat: self.latitude,
            lon: self.longitude,
            elevation_m: self.elevation_m,
        }
    }
}

pub(crate) struct Match {
    pub peak: &'static Peak,
    pub distance_m: f64,
}

pub(crate) type Candidates = Arc<[&'static Peak]>;

fn words(name: &str) -> impl Iterator<Item = String> + '_ {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

fn alias_words<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Vec<String>>, D::Error> {
    Ok(String::deserialize(input)?
        .lines()
        .map(|name| words(name).collect())
        .collect())
}

fn load_catalog() -> Result<Vec<Peak>, String> {
    csv::Reader::from_reader(GzDecoder::new(SUMMITS))
        .deserialize::<Peak>()
        .map(|record| {
            let mut peak = record.map_err(|error| error.to_string())?;
            peak.names.push(words(&peak.name).collect());
            Ok(peak)
        })
        .collect()
}

fn name_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<_> = words(query).collect();
    let is_landform = |word: &str| {
        matches!(
            word,
            "mount" | "mt" | "mountain" | "mtn" | "peak" | "pk" | "summit" | "hill" | "butte"
        )
    };
    // Keep names such as "The Peak" literal when they have no distinctive word.
    if terms.iter().any(|term| {
        !is_landform(term) && !matches!(term.as_str(), "the" | "a" | "an" | "of" | "and")
    }) {
        terms.retain(|term| !is_landform(term));
    }
    terms
}

pub(crate) fn find(query: &str) -> Result<Candidates, &'static str> {
    let terms = name_terms(query);
    let Some((last, leading)) = terms.split_last() else {
        return Ok(Arc::default());
    };
    let peaks = CATALOG
        .get_or_init(load_catalog)
        .as_ref()
        .map_err(String::as_str)?;
    let mut candidates: Vec<_> = peaks
        .iter()
        .filter(|peak| {
            peak.names
                .iter()
                .any(|name| terms.iter().all(|term| name.contains(term)))
        })
        .collect();
    if candidates.is_empty() && last.chars().count() >= 3 {
        candidates.extend(peaks.iter().filter(|peak| {
            peak.names.iter().any(|name| {
                leading.iter().all(|term| name.contains(term))
                    && name.iter().any(|word| word.starts_with(last))
            })
        }));
    }
    Ok(candidates.into())
}

pub(crate) fn find_with_state(
    query: &str,
    state_filter: Option<&str>,
) -> Result<Candidates, &'static str> {
    let candidates = find(query)?;
    let Some(state) = state_filter.filter(|s| !s.trim().is_empty()) else {
        return Ok(candidates);
    };
    Ok(candidates
        .iter()
        .copied()
        .filter(|peak| peak.state.eq_ignore_ascii_case(state))
        .collect::<Vec<_>>()
        .into())
}

pub(crate) fn rank_by_points(
    candidates: &[&'static Peak],
    reference_points: &[(f64, f64)],
    fallback_center: Position,
) -> Vec<Match> {
    let mut matches: Vec<_> = candidates
        .iter()
        .map(|&peak| {
            let distance_m = if reference_points.is_empty() {
                haversine_distance_m(
                    fallback_center.y(),
                    fallback_center.x(),
                    peak.latitude,
                    peak.longitude,
                )
            } else {
                reference_points
                    .iter()
                    .map(|&(lat, lon)| {
                        haversine_distance_m(lat, lon, peak.latitude, peak.longitude)
                    })
                    .min_by(f64::total_cmp)
                    .unwrap_or(f64::INFINITY)
            };
            Match { peak, distance_m }
        })
        .collect();
    matches.sort_by(|a, b| a.distance_m.total_cmp(&b.distance_m));
    matches
}

#[cfg(test)]
pub(super) fn rank(candidates: &[&'static Peak], center: Position) -> Vec<Match> {
    rank_by_points(candidates, &[], center)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(query: &str, center: Position) -> Result<Vec<Match>, &'static str> {
        let candidates = find(query)?;
        Ok(rank(&candidates, center))
    }

    #[test]
    fn larch_mountains_keep_their_details_and_reorder_with_the_map_center() {
        for (center, county, state, elevation) in [
            (Position::new(-122.30, 45.72), "Clark", "Washington", 1066),
            (Position::new(-122.09, 45.53), "Multnomah", "Oregon", 1211),
            (Position::new(-116.27, 48.02), "Shoshone", "Idaho", 1614),
        ] {
            let results = search("Larch Mountain", center).unwrap();
            assert_eq!(
                results
                    .iter()
                    .filter(|hit| hit.peak.name == "Larch Mountain")
                    .count(),
                6
            );
            let nearest = results[0].peak;
            assert_eq!(nearest.name, "Larch Mountain");
            assert_eq!(
                (nearest.county.as_str(), nearest.state.as_str()),
                (county, state)
            );
            assert_eq!(nearest.elevation_m, Some(elevation));
            assert!(
                results
                    .windows(2)
                    .all(|pair| pair[0].distance_m <= pair[1].distance_m)
            );
        }
    }

    #[test]
    fn official_name_is_preserved_for_reworded_queries_and_catalog_aliases() {
        let center = Position::new(-121.76, 46.85);
        for query in ["Rainier Pk.", "Mountain Rainier", "Mt. RAINIER", "Tahoma"] {
            let results = search(query, center).unwrap();
            assert_eq!(results[0].peak.name, "Mount Rainier", "{query}");
        }
        assert!(search("...", center).unwrap().is_empty());
    }

    #[test]
    fn unfinished_peak_name_matches_a_prefix() {
        let center = Position::new(-122.30, 45.72);
        assert_eq!(
            search("Mount Larc", center).unwrap()[0].peak.name,
            "Larch Mountain"
        );
    }

    #[test]
    fn the_peak_keeps_its_literal_landform_term() {
        let candidates = find("The Peak").unwrap();
        assert_eq!(
            candidates
                .iter()
                .filter(|peak| peak.name == "The Peak")
                .count(),
            9
        );
        assert!(candidates.iter().all(|peak| {
            peak.names
                .iter()
                .any(|name| name.iter().any(|word| word == "peak"))
        }));
    }
}
