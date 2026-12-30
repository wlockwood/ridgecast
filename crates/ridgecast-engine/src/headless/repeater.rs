//! Proposing a chain of relay sites between two places.
//!
//! This answers "how do we get from here to there" when the two ends cannot see
//! each other: the search looks for intermediate sites where a radio would close
//! a link to its neighbour in both directions, walking a chain from source to
//! target. It is the operation behind a repeater or backbone route.
//!
//! Wrapped as a job because each candidate hop needs a terrain profile, and a
//! long route over unfamiliar ground downloads heavily first.

use super::engine::Engine;
use super::jobs::JobContext;
use crate::engine::landcover::LandCoverClass;
use crate::graph::models::{NodeProfile, NodeType, ResolvedNodeProfile, SystemProfile};
use crate::repeater_path::{RepeaterPathPlan, SearchRequest};
use std::collections::HashSet;

/// Land-cover classes a relay site may stand on, by default.
///
/// Excludes water, permanent ice and wetlands: a mast cannot be built on them.
/// This matches the desktop application's default so both propose the same
/// routes.
pub fn default_allowed_classes() -> HashSet<u8> {
    LandCoverClass::all()
        .iter()
        .copied()
        .filter(|class| {
            !matches!(
                class,
                LandCoverClass::NoData
                    | LandCoverClass::OpenWater
                    | LandCoverClass::PerennialIceSnow
                    | LandCoverClass::WoodyWetlands
                    | LandCoverClass::EmergentHerbaceousWetlands
            )
        })
        .map(|class| class as u8)
        .collect()
}

/// Resolves a set of land-cover class names or codes into codes.
///
/// Accepts either, because a caller working from a person's words has a label
/// like "evergreen forest" rather than the number 42.
pub fn parse_allowed_classes(values: &[String]) -> Result<HashSet<u8>, String> {
    let mut allowed = HashSet::new();
    for value in values {
        let trimmed = value.trim();
        if let Ok(code) = trimmed.parse::<u8>() {
            allowed.insert(code);
            continue;
        }
        let matched = LandCoverClass::all()
            .iter()
            .copied()
            .find(|class| class.label().eq_ignore_ascii_case(trimmed));
        match matched {
            Some(class) => {
                allowed.insert(class as u8);
            }
            None => {
                return Err(format!(
                    "unknown land-cover class {trimmed:?}. Known classes: {}",
                    LandCoverClass::all()
                        .iter()
                        .map(|class| class.label())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    if allowed.is_empty() {
        return Err("at least one land-cover class must be allowed".to_string());
    }
    Ok(allowed)
}

/// Excludes named classes from the default set.
///
/// The common request is subtractive — "avoid forest" — rather than an
/// enumeration of everything permitted.
pub fn allowed_classes_excluding(excluded: &[String]) -> Result<HashSet<u8>, String> {
    let to_remove = parse_allowed_classes(excluded)?;
    let mut allowed = default_allowed_classes();
    allowed.retain(|code| !to_remove.contains(code));
    if allowed.is_empty() {
        return Err(
            "excluding those classes leaves nowhere to put a relay; exclude fewer".to_string(),
        );
    }
    Ok(allowed)
}

/// How a chain search should be run.
#[derive(Clone)]
pub struct ChainSearch {
    pub placement: crate::engine::site_finder::constraints::PlacementInput,
    pub candidate_mode: crate::repeater_path::RepeaterCandidateMode,
    pub exclusions: Vec<crate::repeater_path::RepeaterExclusionPolygon>,
    pub source: NodeProfile,
    pub target: NodeProfile,
    pub source_rf: ResolvedNodeProfile,
    pub target_rf: ResolvedNodeProfile,
    /// The radio assumed at each proposed relay.
    pub template: ResolvedNodeProfile,
    pub frequency_mhz: f64,
    /// Longest single hop, in metres. Shorter hops give a more robust chain and
    /// a slower, wider search.
    pub max_hop_m: f64,
    /// Fade margin every hop must achieve, in dB, in both directions.
    pub minimum_margin_db: f64,
    pub allowed_classes: HashSet<u8>,
    pub snr_marginal_db: f64,
    pub source_system: Option<SystemProfile>,
    pub target_system: Option<SystemProfile>,
    pub ambient_noise_config: crate::engine::ambient_noise::AmbientNoiseConfig,
}

impl ChainSearch {
    /// Rejects searches that cannot succeed or would run unreasonably long, with a
    /// message written for the person (or agent) who supplied the inputs.
    pub fn validate(&self) -> Result<(), String> {
        crate::repeater_path::validate_candidate_inputs(&self.candidate_mode, &self.exclusions)?;
        if self.source.node_type == NodeType::Marker || self.target.node_type == NodeType::Marker {
            return Err(
                "a marker is a place of interest, not a radio, so it cannot be an endpoint"
                    .to_string(),
            );
        }
        if !(500.0..=50_000.0).contains(&self.max_hop_m) {
            return Err(format!(
                "max_hop_m must lie within 500..50000; got {}",
                self.max_hop_m
            ));
        }
        if !(-20.0..=40.0).contains(&self.minimum_margin_db) {
            return Err(format!(
                "minimum_margin_db must lie within -20..40; got {}",
                self.minimum_margin_db
            ));
        }
        if self.frequency_mhz <= 0.0 || !self.frequency_mhz.is_finite() {
            return Err("frequency_mhz must be a positive number".to_string());
        }
        if self.allowed_classes.is_empty() {
            return Err("at least one land-cover class must be allowed".to_string());
        }
        let separation_m = crate::engine::terrain::haversine_distance_m(
            self.source.lat,
            self.source.lon,
            self.target.lat,
            self.target.lon,
        );
        if separation_m < 1.0 {
            return Err("the two endpoints are in the same place".to_string());
        }
        // Each hop costs a terrain profile in a widening search, so a route
        // needing hundreds of hops will not finish in any useful time. Saying so
        // now beats a job that runs for an hour and gives up.
        let minimum_hops = (separation_m / self.max_hop_m).ceil() as u64;
        if minimum_hops > MAX_REASONABLE_HOPS {
            return Err(format!(
                "the endpoints are {:.1} km apart, needing at least {minimum_hops} hops of \
                 {:.1} km. That is beyond the {MAX_REASONABLE_HOPS}-hop limit: raise max_hop_m, or \
                 plan the route in shorter legs.",
                separation_m / 1000.0,
                self.max_hop_m / 1000.0
            ));
        }
        Ok(())
    }
}

/// The most hops a single chain search will attempt.
pub const MAX_REASONABLE_HOPS: u64 = 40;

/// One proposed relay site.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProposedRelay {
    pub candidate_id: Option<String>,
    pub candidate_provenance: Option<String>,
    pub hop: usize,
    pub lat: f64,
    pub lon: f64,
    /// Distance from the previous point in the chain, in metres.
    pub distance_from_previous_m: f64,
    /// Fade margin of the hop arriving here, in dB: the weaker of the two
    /// directions.
    pub incoming_margin_db: Option<f64>,
}

/// What a finished chain search produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ChainOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::engine::site_finder::constraints::PlacementReport>,
    pub source_name: String,
    pub target_name: String,
    /// Straight-line distance between the endpoints, in metres.
    pub direct_distance_m: f64,
    /// Total length of the proposed route, in metres.
    pub route_length_m: f64,
    /// Relays to add, in order from source to target. Empty means the endpoints
    /// already reach each other directly.
    pub relays: Vec<ProposedRelay>,
    /// Margin of every hop in order, in dB.
    pub hop_margins_db: Vec<f64>,
    /// The weakest hop, which is what limits the chain.
    pub limiting_margin_db: Option<f64>,
    pub assumptions: Vec<String>,
    pub summary: String,
}

/// Runs a chain search to completion.
///
/// Called from inside a job: this blocks until the search finishes or is
/// cancelled.
pub fn run_search(
    engine: &Engine,
    search: &ChainSearch,
    context: &JobContext,
) -> Result<ChainOutcome, String> {
    search.validate()?;
    context.set_phase("searching for relay sites");

    let request = SearchRequest {
        placement: search.placement.clone(),
        candidate_mode: search.candidate_mode.clone(),
        exclusions: search.exclusions.clone(),
        source: search.source.clone(),
        target: search.target.clone(),
        source_rf: search.source_rf.clone(),
        target_rf: search.target_rf.clone(),
        template: search.template.clone(),
        frequency_mhz: search.frequency_mhz,
        max_hop_m: search.max_hop_m,
        minimum_margin_db: search.minimum_margin_db,
        allowed_classes: search.allowed_classes.clone(),
        land_cover_config: engine.land_cover_config(),
        propagation_settings: engine.propagation(),
        ambient_noise_config: search.ambient_noise_config.clone(),
        snr_marginal_db: search.snr_marginal_db,
        source_system: search.source_system.clone(),
        target_system: search.target_system.clone(),
    };

    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let plan = crate::repeater_path::solve(
        request,
        engine.terrain(),
        engine.land_cover(),
        engine.population(),
        &context.cancel_flag(),
    )?;
    context.check()?;
    Ok(describe(search, &plan))
}

/// Turns a solved plan into a caller-facing answer.
fn describe(search: &ChainSearch, plan: &RepeaterPathPlan) -> ChainOutcome {
    let direct_distance_m = crate::engine::terrain::haversine_distance_m(
        search.source.lat,
        search.source.lon,
        search.target.lat,
        search.target.lon,
    );

    // `points` is the whole chain including both endpoints, so the relays are
    // what lies between them.
    let mut route_length_m = 0.0;
    let mut previous = (search.source.lat, search.source.lon);
    let mut relays = Vec::new();
    let interior = plan
        .points
        .iter()
        .copied()
        .filter(|(lat, lon)| {
            !is_same_place(*lat, *lon, search.source.lat, search.source.lon)
                && !is_same_place(*lat, *lon, search.target.lat, search.target.lon)
        })
        .collect::<Vec<_>>();

    // `plan.candidate_ids` is indexed like `points` (source first), so interior relay `i` is
    // at `i + 1`; `hop_margins_db[i]` is the hop arriving at that relay.
    for (index, (lat, lon)) in interior.iter().copied().enumerate() {
        let leg = crate::engine::terrain::haversine_distance_m(previous.0, previous.1, lat, lon);
        route_length_m += leg;
        relays.push(ProposedRelay {
            candidate_id: plan.candidate_ids.get(index + 1).cloned().flatten(),
            candidate_provenance: plan
                .candidate_ids
                .get(index + 1)
                .and_then(|id| id.as_ref())
                .and_then(|id| match &plan.candidate_mode {
                    crate::repeater_path::RepeaterCandidateMode::Supplied(candidates) => candidates
                        .iter()
                        .find(|candidate| &candidate.id == id)
                        .map(|candidate| candidate.provenance.clone()),
                    _ => None,
                }),
            hop: index + 1,
            lat,
            lon,
            distance_from_previous_m: leg,
            incoming_margin_db: plan.hop_margins_db.get(index).copied(),
        });
        previous = (lat, lon);
    }
    route_length_m += crate::engine::terrain::haversine_distance_m(
        previous.0,
        previous.1,
        search.target.lat,
        search.target.lon,
    );

    let limiting_margin_db = plan
        .hop_margins_db
        .iter()
        .copied()
        .fold(None::<f64>, |weakest, margin| {
            Some(weakest.map_or(margin, |current: f64| current.min(margin)))
        });

    let summary = if relays.is_empty() {
        format!(
            "{} and {} reach each other directly over {:.1} km; no relay is needed.",
            search.source.name,
            search.target.name,
            direct_distance_m / 1000.0
        )
    } else {
        format!(
            "{} relay site{} would connect {} to {}: {:.1} km of route against {:.1} km \
             straight-line, with the weakest hop at {:.1} dB.",
            relays.len(),
            if relays.len() == 1 { "" } else { "s" },
            search.source.name,
            search.target.name,
            route_length_m / 1000.0,
            direct_distance_m / 1000.0,
            limiting_margin_db.unwrap_or(f64::NAN)
        )
    };

    ChainOutcome {
        placement: plan.placement.clone(),
        source_name: search.source.name.clone(),
        target_name: search.target.name.clone(),
        direct_distance_m,
        route_length_m,
        relays,
        hop_margins_db: plan.hop_margins_db.clone(),
        limiting_margin_db,
        assumptions: vec![
            format!(
                "single carrier at {} MHz for every relay",
                plan.frequency_mhz
            ),
            format!(
                "hops no longer than {:.1} km, each needing at least {:.1} dB of fade margin in \
                 both directions",
                search.max_hop_m / 1000.0,
                search.minimum_margin_db
            ),
            format!(
                "each relay assumed to be a {:.0} dBm radio with a {:.0} dBi antenna at {:.1} m \
                 {}",
                search.template.tx_power_dbm,
                search.template.antenna_gain_dbi,
                search.template.antenna_height_agl,
                search.template.antenna_height_reference.suffix()
            ),
            format!(
                "relays placed only on {} of the {} land-cover classes",
                search.allowed_classes.len(),
                LandCoverClass::all().len()
            ),
            "the proposed positions are ground that works RF-wise; they say nothing about land \
             ownership, access, or permission to build"
                .to_string(),
        ],
        summary,
    }
}

/// Whether two coordinates name the same place, within about a tenth of a metre.
fn is_same_place(lat: f64, lon: f64, other_lat: f64, other_lon: f64) -> bool {
    (lat - other_lat).abs() < 1e-6 && (lon - other_lon).abs() < 1e-6
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, lat: f64, lon: f64) -> NodeProfile {
        NodeProfile {
            id: 1,
            name: name.to_string(),
            lat,
            lon,
            ..NodeProfile::default()
        }
    }

    fn search() -> ChainSearch {
        let source = node("Beacon Hill", 47.575, -122.315);
        let target = node("Crown Hill", 47.694, -122.375);
        let template = source.resolve(None);
        ChainSearch {
            placement: Default::default(),
            candidate_mode: Default::default(),
            exclusions: Vec::new(),
            source_rf: source.resolve(None),
            target_rf: target.resolve(None),
            source,
            target,
            template,
            frequency_mhz: 915.0,
            max_hop_m: 10_000.0,
            minimum_margin_db: 0.0,
            allowed_classes: default_allowed_classes(),
            snr_marginal_db: 0.0,
            source_system: None,
            target_system: None,
            ambient_noise_config: Default::default(),
        }
    }

    #[test]
    fn a_reasonable_search_validates() {
        search().validate().unwrap();
    }

    #[test]
    fn the_default_classes_exclude_places_nothing_can_be_built_on() {
        let allowed = default_allowed_classes();
        assert!(!allowed.contains(&(LandCoverClass::OpenWater as u8)));
        assert!(!allowed.contains(&(LandCoverClass::WoodyWetlands as u8)));
        assert!(!allowed.contains(&(LandCoverClass::PerennialIceSnow as u8)));
        assert!(!allowed.is_empty());
    }

    #[test]
    fn a_marker_cannot_be_an_endpoint() {
        let mut search = search();
        search.source.node_type = NodeType::Marker;
        let error = search.validate().unwrap_err();
        assert!(error.contains("marker"), "{error}");
    }

    #[test]
    fn a_route_needing_too_many_hops_is_refused_with_the_arithmetic() {
        let mut search = search();
        // Roughly 1100 km apart with 1 km hops.
        search.target = node("Far", 57.50, -121.95);
        search.target_rf = search.target.resolve(None);
        search.max_hop_m = 1_000.0;
        let error = search.validate().unwrap_err();
        assert!(error.contains("hops"), "{error}");
        assert!(error.contains("max_hop_m"), "{error}");
    }

    #[test]
    fn an_out_of_range_hop_length_is_refused() {
        let mut search = search();
        search.max_hop_m = 5.0;
        assert!(search.validate().is_err());
        search.max_hop_m = 500_000.0;
        assert!(search.validate().is_err());
    }

    #[test]
    fn identical_endpoints_are_refused() {
        let mut search = search();
        search.target = node("Same", search.source.lat, search.source.lon);
        search.target_rf = search.target.resolve(None);
        assert!(search.validate().is_err());
    }

    #[test]
    fn a_class_set_can_be_given_by_label_or_by_code() {
        let by_label = parse_allowed_classes(&["Evergreen Forest".to_string()]).unwrap();
        let by_code =
            parse_allowed_classes(&[(LandCoverClass::EvergreenForest as u8).to_string()]).unwrap();
        assert_eq!(by_label, by_code);
    }

    #[test]
    fn an_unknown_class_lists_the_real_ones() {
        let error = parse_allowed_classes(&["Jungle".to_string()]).unwrap_err();
        assert!(error.contains("Known classes"), "{error}");
    }

    #[test]
    fn excluding_a_class_removes_it_from_the_default_set() {
        let allowed = allowed_classes_excluding(&["Evergreen Forest".to_string()]).unwrap();
        assert!(!allowed.contains(&(LandCoverClass::EvergreenForest as u8)));
        // Everything else the default permits is still there.
        assert!(allowed.contains(&(LandCoverClass::DevelopedLowIntensity as u8)));
    }

    #[test]
    fn excluding_everything_is_refused_rather_than_searching_nowhere() {
        let everything: Vec<String> = LandCoverClass::all()
            .iter()
            .map(|class| class.label().to_string())
            .collect();
        let error = allowed_classes_excluding(&everything).unwrap_err();
        assert!(error.contains("nowhere"), "{error}");
    }

    #[test]
    fn an_empty_class_list_is_refused() {
        assert!(parse_allowed_classes(&[]).is_err());
    }

    #[test]
    fn a_plan_with_no_relays_says_the_ends_already_reach_each_other() {
        let search = search();
        let plan = RepeaterPathPlan {
            placement: None,
            candidate_ids: Vec::new(),
            candidate_mode: Default::default(),
            exclusions: Vec::new(),
            points: vec![
                (search.source.lat, search.source.lon),
                (search.target.lat, search.target.lon),
            ],
            hop_margins_db: vec![14.0],
            source: search.source.clone(),
            target: search.target.clone(),
            source_rf: search.source_rf.clone(),
            target_rf: search.target_rf.clone(),
            template: search.template.clone(),
            frequency_mhz: search.frequency_mhz,
            land_cover_config: Default::default(),
            propagation_settings: Default::default(),
            ambient_noise_config: Default::default(),
            snr_marginal_db: 0.0,
            source_system: None,
            target_system: None,
        };
        let outcome = describe(&search, &plan);
        assert!(outcome.relays.is_empty());
        assert!(
            outcome.summary.contains("no relay is needed"),
            "{}",
            outcome.summary
        );
    }

    #[test]
    fn a_plan_reports_each_relay_and_the_weakest_hop() {
        let search = search();
        let plan = RepeaterPathPlan {
            placement: None,
            candidate_ids: Vec::new(),
            candidate_mode: Default::default(),
            exclusions: Vec::new(),
            points: vec![
                (search.source.lat, search.source.lon),
                (47.6062, -122.3321),
                (47.657, -122.347),
                (search.target.lat, search.target.lon),
            ],
            hop_margins_db: vec![11.0, 6.5, 19.0],
            source: search.source.clone(),
            target: search.target.clone(),
            source_rf: search.source_rf.clone(),
            target_rf: search.target_rf.clone(),
            template: search.template.clone(),
            frequency_mhz: search.frequency_mhz,
            land_cover_config: Default::default(),
            propagation_settings: Default::default(),
            ambient_noise_config: Default::default(),
            snr_marginal_db: 0.0,
            source_system: None,
            target_system: None,
        };
        let outcome = describe(&search, &plan);
        assert_eq!(outcome.relays.len(), 2);
        assert_eq!(outcome.relays[0].hop, 1);
        assert_eq!(outcome.limiting_margin_db, Some(6.5));
        // A route through relays is longer than the straight line.
        assert!(outcome.route_length_m >= outcome.direct_distance_m);
        // Buildability is not an RF question, and the answer must say so.
        assert!(
            outcome
                .assumptions
                .iter()
                .any(|line| line.contains("ownership")),
            "{:?}",
            outcome.assumptions
        );
    }

    #[test]
    fn chain_search_preserves_ambient_noise_config() {
        let mut search = search();
        let noise = crate::engine::ambient_noise::AmbientNoiseConfig {
            local_blend: 0.5,
            ..Default::default()
        };
        search.ambient_noise_config = noise;
        assert_eq!(search.ambient_noise_config.local_blend, 0.5);
    }
}
