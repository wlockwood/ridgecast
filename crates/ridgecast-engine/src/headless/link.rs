//! Evaluating radio paths: one link, and the signal reaching a point.
//!
//! Two operations live here and they are the same calculation asked twice.
//! [`evaluate_link`] answers "can these two sites talk"; [`signal_at_point`]
//! answers "what would a receiver at this address hear from this network", by
//! evaluating paths from the nearest enabled nodes and keeping the best.
//!
//! Both report a full budget rather than a single number. A fade margin of 8 dB
//! means little on its own; a caller advising a person needs to see the path
//! loss, the noise floor that margin is measured against, the Fresnel clearance,
//! and which terrain data answered.

use super::engine::Engine;
use super::query::validate_coordinate;
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::parallel::LinkEvaluation;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};
use crate::graph::routing::MeshNetwork;

pub use crate::engine::path_budget::{PathBudget, ReferenceLevel};

/// Everything a caller needs to judge one radio path.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LinkReport {
    pub surface_status: crate::engine::itm_dsm::SurfaceStatus,
    pub distance_m: f64,
    pub bearing_deg: f64,
    pub frequency_mhz: f64,
    /// Antenna heights actually used, in metres above the reference each end
    /// declares.
    pub transmit_height_m: f64,
    pub receive_height_m: f64,
    /// Fraction of the first Fresnel zone that is clear. RidgeCast treats 0.6
    /// as the planning threshold, so below that the path is obstructed even if
    /// the budget closes.
    pub fresnel_clearance_ratio: f64,
    pub fresnel_clearance_is_adequate: bool,
    /// Radius of the first Fresnel zone at its widest, in metres.
    pub max_fresnel_radius_m: f64,
    /// Whether line of sight is clear of terrain and clutter.
    pub has_line_of_sight: bool,
    /// Highest bare-earth elevation anywhere along the path, in metres.
    pub highest_terrain_m: f64,
    /// Which elevation datasets answered, and in what proportion.
    pub elevation_sources: String,
    /// Which propagation method produced this, e.g. the ITM or P.1812 badge.
    pub prediction_method: String,
    pub forward: PathBudget,
    /// The reverse direction. A link is only usable if both close, and
    /// asymmetric antennas or noise environments routinely make one fail.
    pub reverse: PathBudget,
    /// The smaller of the two margins: the one that decides whether the link
    /// works.
    pub limiting_fade_margin_db: f64,
    pub link_closes_both_ways: bool,
}

/// Evaluates the path between two resolved endpoints.
///
/// `reference` decides what the margin is measured against. Noise floor is the
/// default because a sensitivity-only figure overstates real-world range
/// wherever man-made noise exists, which is most places anyone puts a radio.
///
/// Not cancellable and may download terrain, so call it from a worker. `Err` covers invalid
/// coordinates or frequency, coincident endpoints, missing terrain, and a propagation model
/// that cannot evaluate the path.
pub fn evaluate_link(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
) -> Result<LinkReport, String> {
    evaluate_link_cancellable(
        engine,
        from,
        to,
        frequency_mhz,
        reference,
        ambient_noise,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
}

/// The propagation and clutter model for a batch of link evaluations, captured once so every
/// link in a job is computed under the same settings even if the engine's change meanwhile.
#[derive(Clone, Debug)]
pub struct LinkEvaluationSettings {
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub land_cover: crate::engine::landcover::LandCoverConfig,
}
impl LinkEvaluationSettings {
    pub fn snapshot(engine: &Engine) -> Self {
        Self {
            propagation: engine.propagation(),
            land_cover: engine.land_cover_config(),
        }
    }
}

/// Worker-thread entry point with cancellation across preparation and evaluation.
pub fn evaluate_link_cancellable(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<LinkReport, String> {
    let settings = LinkEvaluationSettings::snapshot(engine);
    evaluate_link_report(
        engine,
        from,
        to,
        frequency_mhz,
        reference,
        ambient_noise,
        &settings,
        &|| cancel.load(std::sync::atomic::Ordering::Relaxed),
        |land_cover_config| {
            crate::link_eval::prepare_link_profile_with_settings(
                from,
                to,
                frequency_mhz,
                engine.terrain(),
                engine.land_cover(),
                land_cover_config,
                &settings.propagation,
                cancel,
            )
        },
    )
}

/// Broad candidate diagnostics use cached surfaces and retain the caller's
/// cancellation callback throughout the individual evaluation.
pub fn evaluate_link_cached(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
    canceled: &dyn Fn() -> bool,
) -> Result<LinkReport, String> {
    evaluate_link_with_settings_cancellable(
        engine,
        from,
        to,
        frequency_mhz,
        reference,
        ambient_noise,
        &LinkEvaluationSettings::snapshot(engine),
        canceled,
    )
}

/// Cache-only evaluation for multi-link jobs with a single immutable settings snapshot.
pub fn evaluate_link_with_settings(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
    settings: &LinkEvaluationSettings,
) -> Result<LinkReport, String> {
    evaluate_link_with_settings_cancellable(
        engine,
        from,
        to,
        frequency_mhz,
        reference,
        ambient_noise,
        settings,
        &|| false,
    )
}

/// Cache-only evaluation under `settings`; `canceled` is polled throughout and a true result
/// aborts with `Err`. Unlike [`evaluate_link_cancellable`] it does not prepare (download) the
/// terrain profile first.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the public link inputs aligned across settings, cache and cancellation variants"
)]
pub fn evaluate_link_with_settings_cancellable(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
    settings: &LinkEvaluationSettings,
    canceled: &dyn Fn() -> bool,
) -> Result<LinkReport, String> {
    evaluate_link_report(
        engine,
        from,
        to,
        frequency_mhz,
        reference,
        ambient_noise,
        settings,
        canceled,
        |land_cover_config| {
            crate::link_eval::evaluate_link_profile_with_settings_cancellable(
                from,
                to,
                frequency_mhz,
                engine.terrain(),
                engine.land_cover(),
                land_cover_config,
                &settings.propagation,
                canceled,
            )
        },
    )
}

/// Shared body of every `evaluate_link*` entry point. `evaluate` supplies the terrain profile
/// (preparing it or reading only cache, depending on the caller), so validation, budgets and
/// report assembly are identical across them. `canceled` is re-checked between stages.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the public link inputs aligned across settings, cache and cancellation variants"
)]
fn evaluate_link_report(
    engine: &Engine,
    from: &ResolvedNodeProfile,
    to: &ResolvedNodeProfile,
    frequency_mhz: f64,
    reference: ReferenceLevel,
    ambient_noise: &AmbientNoiseConfig,
    settings: &LinkEvaluationSettings,
    canceled: &dyn Fn() -> bool,
    evaluate: impl FnOnce(&crate::engine::landcover::LandCoverConfig) -> Option<LinkEvaluation>,
) -> Result<LinkReport, String> {
    if canceled() {
        return Err("link evaluation canceled".into());
    }
    validate_coordinate(from.lat, from.lon)?;
    validate_coordinate(to.lat, to.lon)?;
    let frequency_mhz = from
        .radio
        .pair_mhz(to.radio, frequency_mhz)
        .ok_or("These radios share a site or have no common channel.")?;
    if frequency_mhz <= 0.0 || !frequency_mhz.is_finite() {
        return Err(format!(
            "frequency_mhz must be a positive number; got {frequency_mhz}"
        ));
    }
    let distance_m =
        crate::engine::terrain::haversine_distance_m(from.lat, from.lon, to.lat, to.lon);
    if distance_m < 1.0 {
        return Err(
            "the two endpoints are in the same place; there is no path to evaluate".to_string(),
        );
    }

    let land_cover_config = &settings.land_cover;
    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let evaluation = evaluate(land_cover_config).ok_or_else(|| {
        if canceled() {
            "link evaluation canceled".to_string()
        } else {
            "no terrain was available for this path, so it cannot be evaluated".to_string()
        }
    })?;
    if canceled() {
        return Err("link evaluation canceled".into());
    }

    if !evaluation.path_loss_db.is_finite() {
        return Err("The selected propagation model cannot evaluate this path: required environmental or geographic inputs are unavailable or outside its contract".into());
    }

    let transmit_height_m = from.antenna_height_agl;
    let receive_height_m = to.antenna_height_agl;

    // Index 0 is `from`: the forward budget is from -> to, the reverse is to -> from.
    let endpoints = [from.clone(), to.clone()];
    let [forward, reverse] = crate::engine::path_budget::build_directional_budgets(
        &evaluation,
        &endpoints,
        crate::engine::path_budget::BudgetContext {
            land_cover: engine.land_cover(),
            population: Some(engine.population()),
            ambient_noise,
            reference,
            canceled,
        },
    );
    let forward = forward?.budget;
    let reverse = reverse?.budget;
    let geometry = crate::link_profile::analyze_profile_summary(
        crate::link_profile::ProfileDiagnosticsRequest {
            evaluation: &evaluation,
            endpoints: &endpoints,
            configured_heights_m: [transmit_height_m, receive_height_m],
        },
        canceled,
    )?;
    let clearance = crate::solve_height::calculate_clearance_ratio(
        &evaluation,
        from,
        to,
        transmit_height_m,
        receive_height_m,
    );
    let highest_terrain_m = evaluation
        .terrain_profile
        .iter()
        .copied()
        .reduce(f64::max)
        .unwrap_or(0.0);
    let limiting_fade_margin_db = forward.fade_margin_db.min(reverse.fade_margin_db);

    if canceled() {
        return Err("link evaluation canceled".into());
    }
    Ok(LinkReport {
        surface_status: evaluation.surface_status.clone(),
        distance_m: evaluation.distance_m,
        bearing_deg: crate::graph::models::bearing_deg(from.lat, from.lon, to.lat, to.lon),
        frequency_mhz,
        transmit_height_m,
        receive_height_m,
        fresnel_clearance_ratio: clearance,
        // 0.6 of the first Fresnel zone is the long-standing planning rule and
        // the target the height solver aims at; see `solve_height`.
        fresnel_clearance_is_adequate: clearance >= 0.6,
        max_fresnel_radius_m: crate::engine::link_budget::max_fresnel_radius_m(
            frequency_mhz,
            evaluation.distance_m,
        ),
        has_line_of_sight: geometry.direct_ray_clear.unwrap_or(false),
        highest_terrain_m,
        elevation_sources: evaluation.terrain_source_summary.clone(),
        prediction_method: evaluation.provenance.badge(),
        limiting_fade_margin_db,
        link_closes_both_ways: forward.closes && reverse.closes,
        forward,
        reverse,
    })
}

/// One node's contribution to the signal at a point.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ServingNode {
    pub node_id: crate::graph::models::NodeId,
    pub node_name: String,
    pub distance_m: f64,
    /// Margin in the direction that matters least — the weaker of the two, since
    /// a usable service needs both.
    pub limiting_fade_margin_db: f64,
    /// Margin from the node down to the receiver.
    pub downlink_fade_margin_db: f64,
    /// Margin from the receiver back up to the node.
    pub uplink_fade_margin_db: f64,
    pub closes_both_ways: bool,
    pub fresnel_clearance_ratio: f64,
    pub prediction_method: String,
    pub surface_status: crate::engine::itm_dsm::SurfaceStatus,
}

/// What a receiver at one location would hear from a bounded network subset.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SignalAtPoint {
    pub lat: f64,
    pub lon: f64,
    /// The receiver assumed at this location, described for the record: the
    /// answer depends entirely on it.
    pub receiver_description: String,
    pub frequency_mhz: f64,
    /// Evaluated nodes that reach this point, best first. An empty list says
    /// nothing about paths omitted, skipped, or unavailable.
    pub serving_nodes: Vec<ServingNode>,
    /// Considered nodes that do not serve, were skipped by configured range,
    /// or could not be evaluated, with the reason.
    pub rejected_nodes: Vec<RejectedNode>,
    /// Which enabled nodes were considered and which paths produced an answer.
    pub evaluation_scope: PointEvaluationScope,
    /// The best margin available here, or `None` if nothing reaches.
    pub best_fade_margin_db: Option<f64>,
    /// A plain-language verdict a caller can relay.
    pub verdict: String,
}

/// Selection limits and calculation availability for a point query.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PointEvaluationScope {
    /// Enabled nodes whose radio profiles could be resolved.
    pub eligible_node_count: usize,
    /// Nearest eligible nodes selected before applying configured ranges.
    pub considered_node_count: usize,
    pub node_limit: usize,
    /// Eligible nodes outside the nearest-node subset; no path was attempted.
    pub omitted_by_cap_count: usize,
    /// Considered nodes excluded by their configured coverage ranges.
    pub skipped_by_range_count: usize,
    /// Considered paths for which a link calculation was attempted.
    pub attempted_node_count: usize,
    /// Paths that returned a valid RF result, whether or not both directions closed.
    pub evaluated_node_count: usize,
    /// Attempted paths with unavailable terrain or another calculation error.
    pub unavailable_node_count: usize,
    /// True only when every eligible node returned a valid RF result.
    pub all_eligible_nodes_evaluated: bool,
}

/// A considered node that does not serve, was range-skipped, or was unavailable.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RejectedNode {
    /// Absent when range/cancellation prevented a calculation.
    pub surface_status: Option<crate::engine::itm_dsm::SurfaceStatus>,
    pub node_id: crate::graph::models::NodeId,
    pub node_name: String,
    pub distance_m: f64,
    pub reason: String,
}

/// How many nearest enabled nodes are considered against a single point.
///
/// Each evaluation is a full terrain profile, so a 500-node network would take
/// minutes. The nearest nodes are the ones that can plausibly serve a point, so
/// the list is sorted by distance and cut here.
pub const MAX_NODES_PER_POINT: usize = 24;

/// Evaluates the signal a receiver at `(lat, lon)` would get from `mesh`.
///
/// This is the question "how much coverage can someone expect at this address"
/// without computing a coverage raster: up to the nearest 24 enabled nodes are
/// considered, with configured ranges applied before calculating their paths.
///
/// `receiver` supplies the radio assumed at the point; its position is overwritten with
/// `(lat, lon)`. Margins use the noise floor, not sensitivity. Cache-only terrain reads, but
/// each path is a full profile, so run it on a worker; `cancel` is polled between nodes and
/// returns `Err("cancelled")`. A per-node failure is recorded in `rejected_nodes`, not
/// returned as `Err`.
pub fn signal_at_point(
    engine: &Engine,
    mesh: &MeshNetwork,
    lat: f64,
    lon: f64,
    receiver: &ResolvedNodeProfile,
    cancel: &dyn Fn() -> bool,
) -> Result<SignalAtPoint, String> {
    validate_coordinate(lat, lon)?;
    let settings = LinkEvaluationSettings::snapshot(engine);
    let frequency_mhz = mesh.frequency_mhz;
    let ambient_noise = mesh.config.ambient_noise.clone();

    let mut receiver = receiver.clone();
    receiver.lat = lat;
    receiver.lon = lon;
    receiver.radio.site = None;
    receiver.radio.follow_peer = receiver.radio.frequency_hz.is_none();

    // Nearest first. Farther nodes may still serve, so report this selection cap.
    let mut candidates: Vec<(f64, ResolvedNodeProfile)> = mesh
        .nodes()
        .filter(|node| node.enabled)
        .filter_map(|node| mesh.resolve_node(node.id))
        .map(|resolved| {
            (
                crate::engine::terrain::haversine_distance_m(resolved.lat, resolved.lon, lat, lon),
                resolved,
            )
        })
        .collect();
    candidates.sort_by(|left, right| left.0.total_cmp(&right.0));
    let eligible_node_count = candidates.len();
    let considered = candidates.len().min(MAX_NODES_PER_POINT);
    let mut scope = PointEvaluationScope {
        eligible_node_count,
        considered_node_count: considered,
        node_limit: MAX_NODES_PER_POINT,
        omitted_by_cap_count: eligible_node_count - considered,
        skipped_by_range_count: 0,
        attempted_node_count: 0,
        evaluated_node_count: 0,
        unavailable_node_count: 0,
        all_eligible_nodes_evaluated: false,
    };

    let mut serving = Vec::new();
    let mut rejected = Vec::new();
    for (distance_m, node) in candidates.into_iter().take(considered) {
        if cancel() {
            return Err("cancelled".to_string());
        }
        // A node's own configured range is a statement about where it is worth
        // predicting at all; honouring it keeps the reply focused and fast.
        if let Some(range_m) = node.coverage_range_m
            && distance_m > range_m
        {
            scope.skipped_by_range_count += 1;
            rejected.push(RejectedNode {
                surface_status: None,
                node_id: node.id,
                node_name: node.name.clone(),
                distance_m,
                reason: format!(
                    "{:.1} km away, beyond this node's {:.1} km configured range",
                    distance_m / 1000.0,
                    range_m / 1000.0
                ),
            });
            continue;
        }
        scope.attempted_node_count += 1;
        match evaluate_link_with_settings_cancellable(
            engine,
            &node,
            &receiver,
            frequency_mhz,
            ReferenceLevel::NoiseFloor,
            &ambient_noise,
            &settings,
            cancel,
        ) {
            Ok(report) => {
                scope.evaluated_node_count += 1;
                if report.link_closes_both_ways {
                    serving.push(ServingNode {
                        node_id: node.id,
                        node_name: node.name.clone(),
                        distance_m: report.distance_m,
                        limiting_fade_margin_db: report.limiting_fade_margin_db,
                        downlink_fade_margin_db: report.forward.fade_margin_db,
                        uplink_fade_margin_db: report.reverse.fade_margin_db,
                        closes_both_ways: true,
                        fresnel_clearance_ratio: report.fresnel_clearance_ratio,
                        prediction_method: report.prediction_method,
                        surface_status: report.surface_status,
                    });
                } else {
                    rejected.push(RejectedNode {
                        surface_status: Some(report.surface_status),
                        node_id: node.id,
                        node_name: node.name.clone(),
                        distance_m: report.distance_m,
                        reason: format!(
                            "does not close: limiting margin {:.1} dB",
                            report.limiting_fade_margin_db
                        ),
                    });
                }
            }
            Err(error) => {
                scope.unavailable_node_count += 1;
                rejected.push(RejectedNode {
                    surface_status: None,
                    node_id: node.id,
                    node_name: node.name.clone(),
                    distance_m,
                    reason: error,
                });
            }
        }
        if cancel() {
            return Err("cancelled".into());
        }
    }

    serving.sort_by(|left, right| {
        right
            .limiting_fade_margin_db
            .total_cmp(&left.limiting_fade_margin_db)
    });
    let best_fade_margin_db = serving.first().map(|node| node.limiting_fade_margin_db);

    scope.all_eligible_nodes_evaluated = scope.evaluated_node_count == eligible_node_count;
    let mut verdict = match serving.first() {
        None if scope.evaluated_node_count == 0 => {
            "No paths could be evaluated, so this result cannot determine whether any node serves this point.".to_string()
        }
        None => "No evaluated node closed in both directions.".to_string(),
        Some(best) => format!(
            "{} serves this point with a {:.1} dB margin at {:.2} km{}. {} serving node{} among the evaluated paths.",
            best.node_name,
            best.limiting_fade_margin_db,
            best.distance_m / 1000.0,
            if best.fresnel_clearance_ratio < 0.6 {
                ", though the path is obstructed (under 60% Fresnel clearance)"
            } else {
                ""
            },
            serving.len(),
            if serving.len() == 1 { "" } else { "s" }
        ),
    };
    verdict.push_str(&format!(
        " Nearest {} of {} eligible enabled nodes considered: {} paths evaluated, {} omitted by the {}-node cap, {} skipped by configured range, {} unavailable.",
        scope.considered_node_count,
        scope.eligible_node_count,
        scope.evaluated_node_count,
        scope.omitted_by_cap_count,
        scope.node_limit,
        scope.skipped_by_range_count,
        scope.unavailable_node_count,
    ));

    Ok(SignalAtPoint {
        lat,
        lon,
        receiver_description: describe_receiver(&receiver),
        frequency_mhz,
        serving_nodes: serving,
        rejected_nodes: rejected,
        evaluation_scope: scope,
        best_fade_margin_db,
        verdict,
    })
}

/// Describes the assumed receiver, so an answer is never separated from the
/// assumptions that produced it.
fn describe_receiver(receiver: &ResolvedNodeProfile) -> String {
    format!(
        "{:.0} dBm transmit, {:.0} dBm sensitivity, {:.0} dBi antenna at {:.1} m {}",
        receiver.tx_power_dbm,
        receiver.rx_sensitivity_dbm,
        receiver.antenna_gain_dbi,
        receiver.antenna_height_agl,
        receiver.antenna_height_reference.suffix()
    )
}

/// The receiver assumed when a caller does not describe one.
///
/// Deliberately a modest handheld rather than a well-sited base station: an
/// optimistic default would overstate coverage, which is the more damaging
/// error when someone is deciding whether a site is worth building.
pub fn default_receiver() -> ResolvedNodeProfile {
    crate::coverage_workspace::default_test_node().resolve(None)
}

/// Builds a resolved endpoint at a bare coordinate, for evaluating a path to
/// somewhere that is not a node in any network.
pub fn endpoint_at(
    lat: f64,
    lon: f64,
    name: &str,
    template: &ResolvedNodeProfile,
) -> ResolvedNodeProfile {
    let mut endpoint = template.clone();
    endpoint.lat = lat;
    endpoint.lon = lon;
    endpoint.name = name.to_string();
    endpoint
}

/// Resolves a node from a network, or builds an endpoint from a coordinate.
///
/// A node `reference` with a `mesh` wins over `coordinate` when both are given; the coordinate
/// endpoint copies its radio from `template`.
pub fn resolved_or_coordinate(
    mesh: Option<&MeshNetwork>,
    reference: Option<&str>,
    coordinate: Option<(f64, f64)>,
    name: &str,
    template: &ResolvedNodeProfile,
) -> Result<ResolvedNodeProfile, String> {
    match (mesh, reference, coordinate) {
        (Some(mesh), Some(reference), _) => {
            let id = super::session::resolve_node_in(mesh, reference)?;
            mesh.resolve_node(id).ok_or_else(|| {
                format!("node {id} could not be resolved against its system profile")
            })
        }
        (_, _, Some((lat, lon))) => {
            validate_coordinate(lat, lon)?;
            Ok(endpoint_at(lat, lon, name, template))
        }
        (None, Some(_), None) => {
            Err("a node name needs an open session; pass coordinates instead".to_string())
        }
        _ => Err("give either a node reference or a lat/lon coordinate".to_string()),
    }
}

/// Turns a bare node profile into a resolved one against a network's systems.
pub fn resolve_against(mesh: &MeshNetwork, node: &NodeProfile) -> ResolvedNodeProfile {
    node.resolve(node.system_id.as_deref().and_then(|id| mesh.get_system(id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::path_budget::budget;

    #[test]
    fn a_point_result_accounts_for_cap_range_and_unavailable_paths() {
        let engine = super::super::engine::TestEngine::new();
        let mut mesh = MeshNetwork::new();
        for id in 0..26 {
            mesh.add_node(NodeProfile {
                id,
                name: format!("Node {id}"),
                lat: 47.0 + f64::from(id) * 0.001,
                lon: -122.0,
                // The colocated node fails before terrain work; every other
                // considered node is excluded by range before terrain work.
                coverage_range_m: Some(1.0),
                ..NodeProfile::default()
            });
        }
        mesh.add_node(NodeProfile {
            id: 100,
            name: "Disabled".into(),
            lat: 47.0,
            lon: -122.0,
            enabled: false,
            ..NodeProfile::default()
        });

        let result =
            signal_at_point(&engine, &mesh, 47.0, -122.0, &default_receiver(), &|| false).unwrap();
        let json = serde_json::to_value(&result).unwrap();
        let scope = &json["evaluation_scope"];
        assert_eq!(scope["eligible_node_count"], 26);
        assert_eq!(scope["considered_node_count"], 24);
        assert_eq!(scope["node_limit"], 24);
        assert_eq!(scope["omitted_by_cap_count"], 2);
        assert_eq!(scope["skipped_by_range_count"], 23);
        assert_eq!(scope["attempted_node_count"], 1);
        assert_eq!(scope["evaluated_node_count"], 0);
        assert_eq!(scope["unavailable_node_count"], 1);
        assert_eq!(scope["all_eligible_nodes_evaluated"], false);
        assert_eq!(
            scope["eligible_node_count"].as_u64().unwrap(),
            scope["considered_node_count"].as_u64().unwrap()
                + scope["omitted_by_cap_count"].as_u64().unwrap()
        );
        assert_eq!(
            scope["considered_node_count"].as_u64().unwrap(),
            scope["evaluated_node_count"].as_u64().unwrap()
                + scope["skipped_by_range_count"].as_u64().unwrap()
                + scope["unavailable_node_count"].as_u64().unwrap()
        );
        assert_eq!(
            scope["attempted_node_count"].as_u64().unwrap(),
            scope["evaluated_node_count"].as_u64().unwrap()
                + scope["unavailable_node_count"].as_u64().unwrap()
        );
        assert_eq!(result.rejected_nodes.len(), 24);
        assert!(result.rejected_nodes.iter().all(|node| node.node_id < 24));
        assert!(result.serving_nodes.is_empty());
        assert!(result.verdict.contains("No paths could be evaluated"));
        assert!(result.verdict.contains("2 omitted by the 24-node cap"));
        assert!(!result.verdict.contains("No node reaches"));
    }

    #[test]
    fn a_range_skip_does_not_claim_to_have_evaluated_a_path() {
        let engine = super::super::engine::TestEngine::new();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Outside range".into(),
            lat: 47.001,
            lon: -122.0,
            coverage_range_m: Some(1.0),
            ..NodeProfile::default()
        });

        let result =
            signal_at_point(&engine, &mesh, 47.0, -122.0, &default_receiver(), &|| false).unwrap();
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["evaluation_scope"]["attempted_node_count"], 0);
        assert_eq!(json["evaluation_scope"]["evaluated_node_count"], 0);
        assert_eq!(json["evaluation_scope"]["skipped_by_range_count"], 1);
        assert_eq!(json["evaluation_scope"]["unavailable_node_count"], 0);
        assert_eq!(
            json["evaluation_scope"]["all_eligible_nodes_evaluated"],
            false
        );
        assert!(result.verdict.contains("No paths could be evaluated"));
        assert_eq!(result.rejected_nodes[0].node_id, 1);
        assert!(result.rejected_nodes[0].reason.contains("configured range"));
    }

    #[test]
    fn the_default_receiver_is_a_modest_one() {
        let receiver = default_receiver();
        // A default that assumed a tower would overstate coverage everywhere.
        assert!(
            receiver.antenna_height_agl <= 10.0,
            "default receiver sits at {} m",
            receiver.antenna_height_agl
        );
        assert!(!describe_receiver(&receiver).is_empty());
    }

    #[test]
    fn an_endpoint_at_a_coordinate_keeps_the_template_radio() {
        let template = default_receiver();
        let endpoint = endpoint_at(47.66057, -122.36857, "Ballard Fred Meyer", &template);
        assert_eq!(endpoint.lat, 47.66057);
        assert_eq!(endpoint.lon, -122.36857);
        assert_eq!(endpoint.name, "Ballard Fred Meyer");
        assert_eq!(endpoint.tx_power_dbm, template.tx_power_dbm);
        assert_eq!(endpoint.antenna_gain_dbi, template.antenna_gain_dbi);
    }

    #[test]
    fn an_endpoint_needs_either_a_node_or_a_coordinate() {
        let template = default_receiver();
        let error = resolved_or_coordinate(None, None, None, "target", &template).unwrap_err();
        assert!(error.contains("node reference"), "{error}");
    }

    #[test]
    fn a_node_name_without_a_session_says_to_use_coordinates() {
        let template = default_receiver();
        let error =
            resolved_or_coordinate(None, Some("Phinney"), None, "target", &template).unwrap_err();
        assert!(error.contains("coordinates"), "{error}");
    }

    #[test]
    fn a_coordinate_endpoint_is_validated() {
        let template = default_receiver();
        // Transposed pair: latitude out of range.
        assert!(
            resolved_or_coordinate(None, None, Some((-122.3, 47.6)), "target", &template).is_err()
        );
    }

    #[test]
    fn a_named_node_resolves_from_the_session_in_preference_to_a_coordinate() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 3,
            name: "Phinney".to_string(),
            lat: 47.676,
            lon: -122.355,
            ..NodeProfile::default()
        });
        let template = default_receiver();
        let resolved = resolved_or_coordinate(
            Some(&mesh),
            Some("Phinney"),
            Some((0.0, 0.0)),
            "target",
            &template,
        )
        .unwrap();
        assert_eq!(resolved.id, 3);
        assert_eq!(resolved.lat, 47.676);
    }

    #[test]
    fn a_budget_that_does_not_close_is_reported_as_such() {
        let mut transmitter = default_receiver();
        transmitter.name = "Hill".to_string();
        transmitter.lat = 47.6;
        transmitter.lon = -122.3;
        let mut receiver = default_receiver();
        receiver.name = "Valley".to_string();
        receiver.lat = 47.7;
        receiver.lon = -122.3;

        let evaluation = LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 200.0,
            distance_m: 11_000.0,
            profile: vec![0.0, 0.0],
            terrain_profile: vec![0.0, 0.0],
            clutter_profile: vec![0.0, 0.0],
            landcover_classes: vec![0, 0],
            landcover_loss_db: 3.0,
            tx_height_m: 2.0,
            rx_height_m: 2.0,
            freq_mhz: 915.0,
            fallback_samples: 0,
            terrain_source_summary: "test".to_string(),
            provenance: Default::default(),
        };
        // A 200 dB loss against a -100 dBm floor cannot close from a handheld.
        let budget = budget(
            &evaluation,
            &transmitter,
            &receiver,
            -100.0,
            ReferenceLevel::NoiseFloor,
            200.0,
            false,
        );
        assert!(!budget.closes, "margin was {}", budget.fade_margin_db);
        assert_eq!(budget.from_name, "Hill");
        assert_eq!(budget.to_name, "Valley");
        assert_eq!(budget.clutter_loss_db, 3.0);
        // An omnidirectional antenna has no off-axis angle to report.
        assert!(budget.transmit_off_axis_deg.is_none());
    }

    #[test]
    fn a_generous_budget_closes_and_reports_its_margin() {
        let mut transmitter = default_receiver();
        transmitter.tx_power_dbm = 40.0;
        transmitter.antenna_gain_dbi = 12.0;
        transmitter.lat = 47.6;
        transmitter.lon = -122.3;
        let mut receiver = default_receiver();
        receiver.lat = 47.61;
        receiver.lon = -122.3;

        let evaluation = LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 100.0,
            distance_m: 1_100.0,
            profile: vec![0.0, 0.0],
            terrain_profile: vec![0.0, 0.0],
            clutter_profile: vec![0.0, 0.0],
            landcover_classes: vec![0, 0],
            landcover_loss_db: 0.0,
            tx_height_m: 2.0,
            rx_height_m: 2.0,
            freq_mhz: 915.0,
            fallback_samples: 0,
            terrain_source_summary: "test".to_string(),
            provenance: Default::default(),
        };
        let budget = budget(
            &evaluation,
            &transmitter,
            &receiver,
            -100.0,
            ReferenceLevel::NoiseFloor,
            100.0,
            false,
        );
        assert!(budget.closes, "margin was {}", budget.fade_margin_db);
        assert!(budget.fade_margin_db > 20.0);
    }

    #[test]
    fn a_directional_transmitter_reports_how_far_off_boresight_the_path_is() {
        let mut transmitter = default_receiver();
        transmitter.lat = 47.6;
        transmitter.lon = -122.3;
        transmitter.antenna_directional = true;
        // Aimed due north, with the receiver due north of it.
        transmitter.antenna_azimuth_deg = 0.0;
        let mut receiver = default_receiver();
        receiver.lat = 47.7;
        receiver.lon = -122.3;

        let evaluation = LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 120.0,
            distance_m: 11_000.0,
            profile: vec![0.0, 0.0],
            terrain_profile: vec![0.0, 0.0],
            clutter_profile: vec![0.0, 0.0],
            landcover_classes: vec![0, 0],
            landcover_loss_db: 0.0,
            tx_height_m: 2.0,
            rx_height_m: 2.0,
            freq_mhz: 915.0,
            fallback_samples: 0,
            terrain_source_summary: "test".to_string(),
            provenance: Default::default(),
        };
        let budget = budget(
            &evaluation,
            &transmitter,
            &receiver,
            -100.0,
            ReferenceLevel::NoiseFloor,
            120.0,
            false,
        );
        let off_axis = budget.transmit_off_axis_deg.expect("directional antenna");
        assert!(off_axis.abs() < 1.0, "off axis by {off_axis} degrees");
    }
}
