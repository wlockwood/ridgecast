//! Candidate-site ranking: how much a proposed site would add to the network.
//!
//! Every candidate is added independently to a baseline excluding all candidates.

use std::collections::{HashMap, HashSet};

use super::population_weights::PopulationWeights;
use crate::analysis::coverage::CoverageIndex;
use crate::analysis::snapshot::{NetworkSnapshot, NodeIx};
use crate::analysis::warnings::AnalysisWarning;
use crate::analysis::{
    assumptions::CandidateWeights,
    builder::permissive_policy,
    disjoint::{DisjointMode, IndependentRouteRequest, independent_routes},
    facilities::FacilityIndex,
    jobs::{AnalysisError, CancellationToken},
    snapshot::{AnalysisEdge, EdgeIx, LinkPolicy},
    sweep::{ServiceDirection, backbone_service_state},
};
use std::sync::Arc;

/// Keep this command distinct from comparisons of total connected service.
pub const LEGACY_RANKING_LABEL: &str = "Rank Candidate Sites (legacy)";
pub const LEGACY_RANKING_HELP: &str = "Score one site at a time. Coverage and population count its own extra footprint even if it cannot reach a hub. A bridge can also reconnect existing sites, whose coverage is excluded from this score. Weights combine normalized gains within this run.";

/// Optional datasets a ranking can draw on. Any that is `None` drops that dimension from the
/// composite score and adds a warning to each row rather than scoring it as zero.
#[derive(Clone, Copy)]
pub struct CandidateInputs<'a> {
    pub coverage: Option<&'a CoverageIndex>,
    pub population: Option<&'a PopulationWeights>,
    pub facilities: Option<&'a FacilityIndex>,
}

/// How a ranking decides what counts as service and how the dimensions are blended.
pub struct CandidateOptions {
    pub policy: LinkPolicy,
    pub direction: ServiceDirection,
    pub route_pair: Option<(NodeIx, NodeIx)>,
    pub weights: CandidateWeights,
}

/// Copy of `snapshot` with the `excluded` nodes disabled and every edge touching them removed.
///
/// Node indices are preserved (excluded nodes stay in the node list, disabled) so `NodeIx`
/// values from the original snapshot remain valid; edge indices are renumbered densely.
/// Incoming lists are left in edge order rather than the builder's far-endpoint order.
fn masked_snapshot(snapshot: &NetworkSnapshot, excluded: &[bool]) -> NetworkSnapshot {
    let mut result = snapshot.clone();
    let mut nodes = snapshot.nodes.to_vec();
    for node in &mut nodes {
        node.enabled &= !excluded[usize::from(node.ix)];
    }
    let mut edges: Vec<AnalysisEdge> = snapshot
        .edges
        .iter()
        .filter(|edge| !excluded[usize::from(edge.from)] && !excluded[usize::from(edge.to)])
        .cloned()
        .collect();
    let count = nodes.len();
    let mut outgoing = vec![Vec::new(); count];
    let mut incoming = vec![Vec::new(); count];
    let mut pairs = if snapshot.edge_by_pair.is_empty() {
        Vec::new()
    } else {
        vec![None; count * count]
    };
    for (ix, edge) in edges.iter_mut().enumerate() {
        edge.ix = ix as EdgeIx;
        outgoing[usize::from(edge.from)].push(edge.ix);
        incoming[usize::from(edge.to)].push(edge.ix);
        if !pairs.is_empty() {
            pairs[usize::from(edge.from) * count + usize::from(edge.to)] = Some(edge.ix);
        }
    }
    for list in &mut outgoing {
        list.sort_by_key(|&ix| edges[ix as usize].to);
    }
    result.nodes = Arc::from(nodes);
    result.edges = Arc::from(edges);
    result.outgoing = outgoing
        .into_iter()
        .map(Arc::from)
        .collect::<Vec<_>>()
        .into();
    result.incoming = incoming
        .into_iter()
        .map(Arc::from)
        .collect::<Vec<_>>()
        .into();
    result.edge_by_pair = Arc::from(pairs);
    result
}

/// Number of node-disjoint routes between the configured route pair, or 0 when there is no pair
/// or an endpoint is missing or disabled. `max_routes = Some(0)` asks only for the count.
fn route_count(
    snapshot: &NetworkSnapshot,
    options: &CandidateOptions,
    cancel: &CancellationToken,
) -> Result<usize, AnalysisError> {
    let Some((source, destination)) = options.route_pair else {
        return Ok(0);
    };
    if source == destination
        || snapshot
            .nodes
            .get(usize::from(source))
            .is_none_or(|n| !n.enabled)
        || snapshot
            .nodes
            .get(usize::from(destination))
            .is_none_or(|n| !n.enabled)
    {
        return Ok(0);
    }
    let mut request = IndependentRouteRequest::new(source, destination, DisjointMode::Node);
    request.max_routes = Some(0);
    Ok(independent_routes(snapshot, &options.policy, &request, cancel)?.max_route_count)
}

/// Convenience wrapper over [`rank_candidates_with_options`] with the permissive link policy,
/// two-way service, no route pair and default weights.
///
/// Returns an empty list on any error (including cancellation and a missing backbone hub).
pub fn rank_candidates(
    snapshot: &NetworkSnapshot,
    candidate_ids: &[crate::graph::models::NodeId],
    _baseline_connected: &[bool],
    coverage: Option<&CoverageIndex>,
    population: Option<&PopulationWeights>,
) -> Vec<CandidateEvaluation> {
    rank_candidates_with_options(
        snapshot,
        candidate_ids,
        CandidateInputs {
            coverage,
            population,
            facilities: None,
        },
        &CandidateOptions {
            policy: permissive_policy(),
            direction: ServiceDirection::TwoWay,
            route_pair: None,
            weights: CandidateWeights::default(),
        },
        &CancellationToken::new(),
    )
    .unwrap_or_default()
}

/// Scores each candidate as if it alone were added to a network that excludes every candidate.
///
/// Each row combines added coverage, added population, resilience gain (fewer nodes cut off
/// from the backbone when any single node fails), new node-disjoint routes for the route pair,
/// and newly served facilities, blended by `options.weights` over the dimensions that have
/// data. Complete scores sort best first, ties and incomplete comparisons by candidate ID. The baseline is computed here from
/// `options`. Errors when more than 512 candidates are given or no non-candidate backbone hub
/// exists.
pub fn rank_candidates_with_options(
    snapshot: &NetworkSnapshot,
    candidate_ids: &[crate::graph::models::NodeId],
    inputs: CandidateInputs<'_>,
    options: &CandidateOptions,
    cancel: &CancellationToken,
) -> Result<Vec<CandidateEvaluation>, AnalysisError> {
    cancel.check()?;
    PopulationWeights::validate_alignment(
        inputs.population,
        inputs.coverage,
        snapshot.nodes.len(),
    )?;
    // Each candidate costs a full set of single-failure sweeps, so the cap bounds run time.
    if candidate_ids.len() > 512 {
        return Err(AnalysisError::InvalidInput(
            "candidate ranking is limited to 512 independently evaluated sites".into(),
        ));
    }
    let candidate_set: HashSet<_> = candidate_ids.iter().copied().collect();
    let baseline_excluded: Vec<bool> = snapshot
        .nodes
        .iter()
        .map(|n| !n.enabled || candidate_set.contains(&n.project_id))
        .collect();
    let hubs: Vec<_> = snapshot
        .nodes
        .iter()
        .filter(|n| !baseline_excluded[usize::from(n.ix)] && n.is_backbone)
        .map(|n| n.ix)
        .collect();
    if hubs.is_empty() {
        return Err(AnalysisError::MissingData(
            "candidate ranking requires a noncandidate backbone hub".into(),
        ));
    }
    let baseline = backbone_service_state(
        snapshot,
        &options.policy,
        &baseline_excluded,
        &hubs,
        options.direction,
    );
    let targets: Vec<_> = snapshot
        .nodes
        .iter()
        .filter(|n| n.enabled && !n.is_backbone && !candidate_set.contains(&n.project_id))
        .map(|n| n.ix)
        .collect();
    let failures: Vec<_> = snapshot
        .nodes
        .iter()
        .filter(|n| n.enabled && !candidate_set.contains(&n.project_id))
        .map(|n| n.ix)
        .collect();
    // Sum, over every single-node failure, of non-backbone targets left without backbone service.
    let disconnected_total = |excluded: &[bool]| -> Result<usize, AnalysisError> {
        let mut total = 0;
        let mut removed = excluded.to_vec();
        for &failure in &failures {
            cancel.check()?;
            removed[usize::from(failure)] = true;
            let state = backbone_service_state(
                snapshot,
                &options.policy,
                &removed,
                &hubs,
                options.direction,
            );
            total += targets
                .iter()
                .filter(|&&target| target != failure && !state.connected[usize::from(target)])
                .count();
            removed[usize::from(failure)] = excluded[usize::from(failure)];
        }
        Ok(total)
    };
    let baseline_lost = disconnected_total(&baseline_excluded)?;
    let baseline_routes = if options.route_pair.is_some() {
        route_count(
            &masked_snapshot(snapshot, &baseline_excluded),
            options,
            cancel,
        )?
    } else {
        0
    };
    let mut rows = measure_coverage(
        snapshot,
        candidate_ids,
        &baseline.connected,
        &inputs,
        cancel,
    )?;
    for row in &mut rows {
        cancel.check()?;
        let Some(candidate) = snapshot
            .nodes
            .iter()
            .find(|n| n.project_id == row.candidate_id && n.enabled)
        else {
            continue;
        };
        let mut augmented_excluded = baseline_excluded.clone();
        augmented_excluded[usize::from(candidate.ix)] = false;
        let augmented = backbone_service_state(
            snapshot,
            &options.policy,
            &augmented_excluded,
            &hubs,
            options.direction,
        );
        let lost = disconnected_total(&augmented_excluded)?;
        row.route_gain_available = options.route_pair.is_some();
        row.backbone_reachable = Some(augmented.connected[usize::from(candidate.ix)]);
        row.raw_metrics.baseline_failure_disconnected = baseline_lost;
        row.raw_metrics.augmented_failure_disconnected = lost;
        row.raw_metrics.resilience_gain = baseline_lost.saturating_sub(lost);
        row.raw_metrics.new_independent_routes = if options.route_pair.is_some() {
            route_count(
                &masked_snapshot(snapshot, &augmented_excluded),
                options,
                cancel,
            )?
            .saturating_sub(baseline_routes)
        } else {
            0
        };
        if let Some(facilities) = inputs.facilities {
            let (unknown, gain) = facilities.gain_counts(&baseline.connected, &augmented.connected);
            row.service
                .set_facilities(facilities.facilities.len(), unknown, gain);
            row.facility_gain_available = unknown == 0;
            row.raw_metrics.new_facilities_served = gain;
        }
    }
    let max_resilience = rows
        .iter()
        .map(|r| r.raw_metrics.resilience_gain)
        .max()
        .unwrap_or(0);
    // A known gain cannot be expressed as a fraction of an unknown maximum.
    // Keep each comparison independent so other dimensions remain usable.
    let maximum = |gain: fn(&CandidateEvaluation) -> Option<f64>| {
        rows.iter()
            .try_fold(0.0_f64, |best, row| gain(row).map(|v| best.max(v)))
    };
    let max_coverage = maximum(|r| r.service.exact_cells().map(|n| n as f64));
    let max_population = maximum(|r| r.service.exact_population());
    let max_routes = maximum(|r| {
        r.route_gain_available
            .then_some(r.raw_metrics.new_independent_routes as f64)
    });
    let max_facilities = maximum(|r| {
        r.facility_gain_available
            .then_some(r.raw_metrics.new_facilities_served as f64)
    });
    let fraction = |v: f64, max: f64| if max == 0.0 { 0.0 } else { v / max };
    let w = options.weights;
    for row in &mut rows {
        let raw = &row.raw_metrics;
        row.normalized_metrics = CandidateNormalizedMetrics {
            coverage_score: max_coverage.map(|max| fraction(raw.added_coverage_cells as f64, max)),
            population_score: max_population.map(|max| fraction(raw.added_population, max)),
            resilience_score: fraction(raw.resilience_gain as f64, max_resilience as f64),
            routes_score: max_routes.map(|max| fraction(raw.new_independent_routes as f64, max)),
            facilities_score: max_facilities
                .map(|max| fraction(raw.new_facilities_served as f64, max)),
        };
        let n = &row.normalized_metrics;
        let dimensions = [
            (n.coverage_score, w.coverage),
            (n.population_score, w.population),
            (Some(n.resilience_score), w.resilience),
            (n.routes_score, w.routes),
            (n.facilities_score, w.facilities),
        ];
        let mut weight = 0.0;
        let mut score = 0.0;
        for (value, w) in dimensions {
            if let Some(value) = value
                && w.is_finite()
                && w > 0.0
            {
                score += value * w;
                weight += w;
            }
        }
        row.composite_score = if weight > 0.0 { score / weight } else { 0.0 };
    }
    // Preserve ID order when missing evidence could change the ranking.
    let rankable = (w.coverage <= 0. || max_coverage.is_some())
        && (w.population <= 0. || max_population.is_some())
        && (w.facilities <= 0. || max_facilities.is_some())
        && (w.coverage > 0.
            || w.population > 0.
            || w.facilities > 0.
            || w.resilience > 0.
            || (w.routes > 0. && max_routes.is_some()));
    if !rankable {
        rows.sort_by_key(|row| row.candidate_id);
        return Ok(rows);
    }
    for row in &mut rows {
        row.ranking_available = true;
    }
    rows.sort_by(|a, b| {
        b.composite_score
            .total_cmp(&a.composite_score)
            .then_with(|| a.candidate_id.cmp(&b.candidate_id))
    });
    Ok(rows)
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CandidateRawMetrics {
    /// Reduction in total single-failure disconnections versus the baseline.
    pub resilience_gain: usize,
    pub baseline_failure_disconnected: usize,
    pub augmented_failure_disconnected: usize,
    /// Two-way coverage cells the candidate serves that the baseline network does not.
    pub added_coverage_cells: u64,
    /// People in those added cells, from population density times hexagon area.
    pub added_population: f64,
    pub new_facilities_served: usize,
    pub new_independent_routes: usize,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CandidateNormalizedMetrics {
    /// Added coverage as a fraction of the best candidate's added coverage.
    pub coverage_score: Option<f64>,
    /// Added population as a fraction of the best candidate's added population.
    pub population_score: Option<f64>,
    /// Reduction in failure disconnections, normalized against the best candidate.
    pub resilience_score: f64,
    pub routes_score: Option<f64>,
    pub facilities_score: Option<f64>,
}

/// Evaluation of a candidate site's marginal value. Normalized scores are relative to the best
/// candidate in the same run.
#[derive(Clone, Debug)]
pub struct CandidateEvaluation {
    pub service: super::service::ServiceTotals,
    pub ranking_available: bool,
    pub route_gain_available: bool,
    /// False when facility service could not be determined; facility gain is then not scored.
    pub facility_gain_available: bool,
    /// True only when every added cell had population data.
    pub population_gain_available: bool,
    pub candidate_id: crate::graph::models::NodeId,
    /// Whether the candidate has a two-way path to the backbone once added.
    /// `None` when it could not be determined, which is not the same as `false`.
    pub backbone_reachable: Option<bool>,
    pub raw_metrics: CandidateRawMetrics,
    pub normalized_metrics: CandidateNormalizedMetrics,
    pub composite_score: f64,
    pub warnings: Vec<AnalysisWarning>,
}

// Version 2 keeps the metric names and represents unavailable numbers as
// null. Internal legacy scores and zero-initialized counters stay private.
impl serde::Serialize for CandidateEvaluation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut raw = serde_json::json!(self.raw_metrics);
        for (present, metric) in [
            (self.service.exact_cells().is_some(), "added_coverage_cells"),
            (self.population_gain_available, "added_population"),
            (self.facility_gain_available, "new_facilities_served"),
            (self.route_gain_available, "new_independent_routes"),
        ] {
            if !present {
                raw[metric] = serde_json::Value::Null;
            }
        }
        serde_json::json!({
            "service_schema": 2,
            "service": self.service,
            "ranking_available": self.ranking_available,
            "route_gain_available": self.route_gain_available,
            "facility_gain_available": self.facility_gain_available,
            "population_gain_available": self.population_gain_available,
            "candidate_id": self.candidate_id,
            "backbone_reachable": self.backbone_reachable,
            "raw_metrics": raw,
            "normalized_metrics": self.normalized_metrics,
            "composite_score": self.ranking_available.then_some(self.composite_score),
            "warnings": self.warnings.iter().map(ToString::to_string).collect::<Vec<_>>(),
        })
        .serialize(serializer)
    }
}

/// Measure the coverage and population gained by each project ID from the
/// supplied masks. The caller adds other dimensions and normalizes the set.
fn measure_coverage(
    snapshot: &NetworkSnapshot,
    candidate_ids: &[crate::graph::models::NodeId],
    baseline_connected: &[bool],
    inputs: &CandidateInputs<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<CandidateEvaluation>, AnalysisError> {
    let CandidateInputs {
        coverage: coverage_index,
        population,
        ..
    } = *inputs;
    cancel.check()?;
    let index_of: HashMap<crate::graph::models::NodeId, NodeIx> = snapshot
        .nodes
        .iter()
        .map(|node| (node.project_id, node.ix))
        .collect();
    let candidate_id_set: HashSet<crate::graph::models::NodeId> =
        candidate_ids.iter().copied().collect();

    // The baseline is what the network already serves: connected nodes that are
    // not themselves candidates. Including a candidate here would hide exactly
    // the coverage we are trying to measure.
    let baseline_nodes: Vec<usize> = snapshot
        .nodes
        .iter()
        .filter(|node| {
            node.enabled
                && baseline_connected
                    .get(usize::from(node.ix))
                    .copied()
                    .unwrap_or(false)
                && !candidate_id_set.contains(&node.project_id)
        })
        .map(|node| usize::from(node.ix))
        .collect();

    let coverage_available = coverage_index.is_some_and(|index| index.service_available());
    let baseline_coverage = coverage_index
        .filter(|_| coverage_available)
        .map(|index| index.union_for_nodes(&baseline_nodes));

    let mut baseline_unknown = coverage_index
        .filter(|index| index.has_omissions())
        .map(|index| index.missing_for_nodes(&baseline_nodes, cancel))
        .transpose()?;
    if let (Some(unknown), Some(served)) = (&mut baseline_unknown, &baseline_coverage) {
        unknown.difference_with(served);
    }
    candidate_ids
        .iter()
        .map(|id| -> Result<CandidateEvaluation, AnalysisError> {
            cancel.check()?;
            let mut warnings = Vec::new();
            let mut raw = CandidateRawMetrics::default();
            let mut population_gain_available = false;
            let mut service = super::service::ServiceTotals::default();

            let node = index_of.get(id).copied();
            if node.is_none() {
                warnings.push(AnalysisWarning::PartialResult {
                    completed: 0,
                    total: 1,
                });
            }

            if let (Some(index), Some(baseline), Some(ix)) =
                (coverage_index, baseline_coverage.as_ref(), node)
            {
                let mut added = (*index.two_way_masks[usize::from(ix)]).clone();
                added.difference_with(baseline);
                let unknown = if let Some(before) = &baseline_unknown {
                    let mut unknown = index.missing_for_nodes(&[usize::from(ix)], cancel)?;
                    unknown.difference_with(baseline);
                    unknown.union_with(before);
                    added.difference_with(&unknown);
                    unknown.count_ones() as usize
                } else {
                    0
                };
                service = super::service::ServiceTotals::measure(
                    index,
                    added.count_ones(),
                    added.iter_set_bits(),
                    unknown,
                    population,
                    cancel,
                )?;
                raw.added_coverage_cells = service.exact_cells().unwrap_or_default();
                if let Some(total) = service.exact_population() {
                    raw.added_population = total;
                    population_gain_available = true;
                }
                if service.known_population.is_none() {
                    warnings.push(AnalysisWarning::PopulationDataUnavailable);
                }
            } else {
                warnings.push(AnalysisWarning::CoverageDataUnavailable);
            }

            // This reports whether the candidate *already* holds backbone
            // service in the current graph. It does not predict links from a
            // site that is not yet in the network, so an unknown node stays
            // `None` rather than being claimed reachable.
            let backbone_reachable =
                node.and_then(|ix| baseline_connected.get(usize::from(ix)).copied());

            Ok(CandidateEvaluation {
                service,
                ranking_available: false,
                route_gain_available: false,
                facility_gain_available: false,
                population_gain_available,
                candidate_id: *id,
                backbone_reachable,
                raw_metrics: raw,
                normalized_metrics: CandidateNormalizedMetrics::default(),
                composite_score: 0.0,
                warnings,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::coverage::CoverageIndex;
    use crate::analysis::fixtures::SnapshotBuilder;
    use crate::analysis::snapshot::ScenarioRevision;
    use crate::engine::population::PopulationManager;
    use std::sync::Arc;

    #[test]
    fn service_report_parity_incomplete_leader_withholds_shared_denominators() {
        use crate::analysis::{
            coverage::{DenseBitSet, ServiceMasks},
            facilities::FacilityCoverage,
        };
        let snapshot = SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .mutual(0, 1)
            .mutual(0, 2)
            .build();
        let mut index = CoverageIndex::new_empty(snapshot.revision, 3, 11);
        for (site, confirmed) in [(1, 5), (2, 10)] {
            for cell in 0..confirmed {
                Arc::make_mut(&mut index.two_way_masks[site]).set_bit(cell);
            }
        }
        let empty = || (0..3).map(|_| DenseBitSet::new(11)).collect::<Vec<_>>();
        let mut rx = empty();
        rx[2].set_bit(10);
        index.evidence = Some(ServiceMasks {
            receipt: crate::jobs::ServiceReceipt {
                schema: 2,
                version: 1,
                input_digest: [1; 32],
                data_digest: [2; 32],
                method: crate::jobs::CoverageAlgorithm::VertexGrid,
                requested_radius_m: 100.,
                radius_m: 100.,
                cells: 11,
                live_data: None,
            },
            extent: crate::headless::Bounds::around(0., 0., 1000.),
            minimum_margin_db_tenths: 0,
            missing_directions: 1,
            tx: empty().into(),
            rx: rx.into(),
        });
        let facilities = FacilityIndex {
            facilities: vec![FacilityCoverage {
                id: "clinic".into(),
                graph_attachment: false,
                name: "Clinic".into(),
                serving_sites: vec![1],
                unknown_sites: vec![2],
                unavailable_reason: None,
            }],
        };
        let population = PopulationWeights::fixture(vec![Some(1.); 11]);
        let rows = rank_candidates_with_options(
            &snapshot,
            &[2, 1],
            CandidateInputs {
                coverage: Some(&index),
                population: Some(&population),
                facilities: Some(&facilities),
            },
            &CandidateOptions {
                policy: permissive_policy(),
                direction: ServiceDirection::TwoWay,
                route_pair: None,
                weights: Default::default(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
        let output = serde_json::to_value(&rows).unwrap();
        assert_eq!(output[0]["raw_metrics"]["added_coverage_cells"], 5);
        assert_eq!(output[0]["raw_metrics"]["added_population"], 5.);
        assert_eq!(output[0]["raw_metrics"]["new_facilities_served"], 1);
        assert_eq!(output[1]["service"]["affected_cells"], 10);
        assert_eq!(output[1]["service"]["unknown_cells"], 1);
        for row in output.as_array().unwrap() {
            assert!(row["composite_score"].is_null());
            for key in ["coverage_score", "population_score", "facilities_score"] {
                assert_eq!(
                    row["normalized_metrics"].get(key),
                    Some(&serde_json::Value::Null),
                    "{key}"
                );
            }
            assert!(row["normalized_metrics"]["resilience_score"].is_number());
        }
    }

    #[test]
    fn population_gain_requires_every_added_cell_and_uses_retained_resolution() {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let dir = tempfile::tempdir().unwrap();
        let snapshot = SnapshotBuilder::with_nodes(2)
            .backbone(0)
            .mutual(0, 1)
            .build();
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 2, 2);
        Arc::make_mut(&mut index.two_way_masks[1]).set_bit(0);
        Arc::make_mut(&mut index.two_way_masks[1]).set_bit(1);
        let manager = PopulationManager::new(Some(dir.path().to_path_buf()));
        let options = CandidateOptions {
            policy: permissive_policy(),
            direction: ServiceDirection::TwoWay,
            route_pair: None,
            weights: CandidateWeights {
                coverage: 1.0,
                population: 1.0,
                resilience: 0.0,
                routes: 0.0,
                facilities: 0.0,
            },
        };
        let evaluate = |centers: &[(f64, f64)], radius| {
            let population = PopulationWeights::from_cells(
                &manager.loaded_tiles(),
                centers,
                radius,
                &CancellationToken::new(),
            )
            .unwrap();
            rank_candidates_with_options(
                &snapshot,
                &[1],
                CandidateInputs {
                    coverage: Some(&index),
                    population: Some(&population),
                    facilities: None,
                },
                &options,
                &CancellationToken::new(),
            )
            .unwrap()
            .remove(0)
        };
        let centers = [(0.75, 0.25), (0.75, 0.75)];
        let empty = evaluate(&centers, 100.0);
        assert!(!empty.population_gain_available);
        assert!(
            empty
                .warnings
                .contains(&AnalysisWarning::PopulationDataUnavailable)
        );
        assert_eq!(
            empty.composite_score, 1.0,
            "unknown population does not dilute known coverage"
        );
        let path = dir.path().join("usa_ppp_2020_UNadj_constrained.tif");
        let mut encoder = TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[0.5f64, 0.5, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0.0f64, 0.0, 0.0, 0.0, 1.0, 0.0][..],
            )
            .unwrap();
        image.write_data(&[10.0, 0.0, -9999.0, 20.0]).unwrap();
        drop(encoder);
        assert!(manager.load_cached_country("USA"));
        let partial = evaluate(&[(0.75, 0.25), (40.0, 40.0)], 100.0);
        assert!(!partial.population_gain_available);
        assert_eq!(partial.composite_score, 1.0);
        let nodata = evaluate(&[(0.75, 0.25), (0.25, 0.25)], 100.0);
        assert!(!nodata.population_gain_available);
        let known = evaluate(&centers, 100.0);
        let coarser = evaluate(&centers, 200.0);
        assert!(known.population_gain_available);
        assert!(known.raw_metrics.added_population > 0.0);
        assert!(
            (coarser.raw_metrics.added_population / known.raw_metrics.added_population - 4.0).abs()
                < 1e-12
        );
        let zero = evaluate(&[(0.75, 0.75); 2], 100.0);
        assert!(zero.population_gain_available);
        assert_eq!(zero.raw_metrics.added_population, 0.0);
        assert!(
            !zero
                .warnings
                .contains(&AnalysisWarning::PopulationDataUnavailable)
        );
    }

    #[test]
    fn network_inputs_candidates_are_isolated_order_invariant_and_cancellable() {
        let snapshot = SnapshotBuilder::with_nodes(5)
            .backbone(0)
            .mutual(0, 1)
            .mutual(1, 2)
            .mutual(0, 3)
            .mutual(3, 2)
            .mutual(0, 4)
            .build();
        let facilities = FacilityIndex {
            facilities: vec![crate::analysis::facilities::FacilityCoverage {
                id: "hospital".into(),
                graph_attachment: false,
                name: "Hospital".into(),
                serving_sites: vec![3],
                unknown_sites: vec![],
                unavailable_reason: None,
            }],
        };
        let inputs = || CandidateInputs {
            coverage: None,
            population: None,
            facilities: Some(&facilities),
        };
        let options = CandidateOptions {
            policy: permissive_policy(),
            direction: ServiceDirection::TwoWay,
            route_pair: Some((0, 2)),
            weights: CandidateWeights::default(),
        };
        let ranked = rank_candidates_with_options(
            &snapshot,
            &[3, 4],
            inputs(),
            &options,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(ranked[0].candidate_id, 3);
        assert_eq!(ranked[0].raw_metrics.resilience_gain, 1);
        assert_eq!(ranked[0].raw_metrics.new_independent_routes, 1);
        assert_eq!(ranked[0].raw_metrics.new_facilities_served, 1);
        let reversed = rank_candidates_with_options(
            &snapshot,
            &[4, 3],
            inputs(),
            &options,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&ranked).unwrap(),
            serde_json::to_value(&reversed).unwrap()
        );
        let canceled = CancellationToken::new();
        canceled.cancel();
        assert!(
            rank_candidates_with_options(&snapshot, &[3], inputs(), &options, &canceled).is_err()
        );
        assert_eq!(snapshot.nodes.len(), 5);
        assert!(snapshot.nodes.iter().all(|node| node.enabled));
    }

    #[test]
    fn network_inputs_two_candidates_cannot_combine_to_fake_an_individual_gain() {
        let snapshot = SnapshotBuilder::with_nodes(4)
            .backbone(0)
            .mutual(0, 2)
            .mutual(2, 3)
            .mutual(3, 1)
            .build();
        let rows = rank_candidates(&snapshot, &[2, 3], &[true; 4], None, None);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.raw_metrics.resilience_gain == 0));
        assert!(
            rows.iter()
                .find(|row| row.candidate_id == 3)
                .unwrap()
                .backbone_reachable
                == Some(false)
        );
    }

    fn snapshot_with(node_count: usize) -> NetworkSnapshot {
        SnapshotBuilder::with_nodes(node_count).backbone(0).build()
    }

    #[test]
    fn a_candidate_is_credited_only_with_coverage_the_network_lacks() {
        // Node 0 is the existing network covering cells 0-3. Candidate n1 adds
        // cells 4-5, candidate n2 only duplicates what node 0 already has.
        let snapshot = snapshot_with(3);
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 8);
        let mut set = |node: usize, cells: &[usize]| {
            let mask = Arc::get_mut(&mut index.two_way_masks[node]).unwrap();
            for &cell in cells {
                mask.set_bit(cell);
            }
        };
        set(0, &[0, 1, 2, 3]);
        set(1, &[2, 3, 4, 5]);
        set(2, &[0, 1]);

        let ranked = rank_candidates(&snapshot, &[1, 2], &[true, true, true], Some(&index), None);
        assert_eq!(ranked[0].candidate_id, 1);
        assert_eq!(ranked[0].raw_metrics.added_coverage_cells, 2);
        assert_eq!(ranked[1].candidate_id, 2);
        assert_eq!(ranked[1].raw_metrics.added_coverage_cells, 0);
        // Normalized against the best candidate in this run.
        assert_eq!(ranked[0].normalized_metrics.coverage_score, Some(1.0));
        assert_eq!(ranked[1].normalized_metrics.coverage_score, Some(0.0));
    }

    #[test]
    fn a_backbone_isolated_existing_node_does_not_count_toward_the_baseline() {
        // Node 1 covers 0-3 but is cut off from the backbone, so the candidate
        // covering the same cells is adding genuinely new service.
        let snapshot = snapshot_with(3);
        let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 8);
        let mut set = |node: usize, cells: &[usize]| {
            let mask = Arc::get_mut(&mut index.two_way_masks[node]).unwrap();
            for &cell in cells {
                mask.set_bit(cell);
            }
        };
        set(1, &[0, 1, 2, 3]);
        set(2, &[0, 1, 2, 3]);

        let ranked = rank_candidates(&snapshot, &[2], &[true, false, true], Some(&index), None);
        assert_eq!(ranked[0].raw_metrics.added_coverage_cells, 4);
    }

    #[test]
    fn missing_coverage_is_reported_rather_than_scored_as_zero_gain() {
        let snapshot = snapshot_with(2);
        let ranked = rank_candidates(&snapshot, &[1], &[true, true], None, None);
        assert_eq!(ranked.len(), 1);
        assert!(
            ranked[0]
                .warnings
                .contains(&AnalysisWarning::CoverageDataUnavailable)
        );
        assert_eq!(ranked[0].raw_metrics.added_coverage_cells, 0);
    }

    #[test]
    fn equal_scores_keep_a_stable_order() {
        let snapshot = snapshot_with(3);
        let index = CoverageIndex::new_empty(ScenarioRevision(1), 3, 8);
        let ranked = rank_candidates(&snapshot, &[2, 1], &[true, true, true], Some(&index), None);
        assert_eq!(
            ranked.iter().map(|e| e.candidate_id).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn backup_relay_has_resilience_gain_and_other_candidates_cannot_help_it() {
        let snapshot = SnapshotBuilder::with_nodes(5)
            .backbone(0)
            .mutual(0, 1)
            .mutual(1, 2)
            .mutual(0, 3)
            .mutual(3, 2)
            .mutual(0, 4)
            .build();
        let ranked = rank_candidates(&snapshot, &[4, 3], &[true; 5], None, None);
        let backup = ranked.iter().find(|row| row.candidate_id == 3).unwrap();
        let leaf = ranked.iter().find(|row| row.candidate_id == 4).unwrap();
        assert!(backup.normalized_metrics.resilience_score > 0.0);
        assert_eq!(leaf.normalized_metrics.resilience_score, 0.0);
        assert_eq!(ranked[0].candidate_id, 3);
    }
}
