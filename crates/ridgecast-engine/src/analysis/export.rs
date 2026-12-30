use super::connectivity::BackboneConnectivityResult;
use super::resilience::{FailureImpactSummary, ResilienceResult};
use super::routing::RouteResult;

/// RFC 4180 quoting: wraps in quotes (doubling embedded quotes) only when needed.
pub fn csv_field(value: impl std::fmt::Display) -> String {
    let value = value.to_string();
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}

/// An unmodeled or unavailable value becomes an empty cell, never 0.
fn optional_csv_field(value: Option<impl std::fmt::Display>) -> String {
    value.map(csv_field).unwrap_or_default()
}

/// Shared suffix for selected failures, candidates and every N-1 row.
/// Keep the original exact totals separate from lower bounds.
pub const SERVICE_COLUMNS: &str = "service_schema,coverage_status,study_cells,eligible_cells,unknown_cells,affected_cells,area_km2,method,radius_m,minimum_margin_db_tenths,missing_directions,population_status,known_population,population_known_cells,population_missing_cells,facility_status,facilities_total,facilities_unknown,facilities_affected,direction,contributors,omitted_contributors,min_lat,min_lon,max_lat,max_lon";

/// Participant IDs apply to the entire study. Emit once to avoid a
/// quadratic CSV on a full network sweep.
pub fn service_fields(
    t: &super::service::ServiceTotals,
    study: Option<&super::readiness::ServiceStudy>,
    first: bool,
) -> String {
    let ids = |nodes: &[crate::graph::models::NodeId]| {
        nodes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(";")
    };
    let identity = study.filter(|_| first);
    [
        "2".into(),
        t.coverage_status.label().into(),
        optional_csv_field(t.study_cells),
        optional_csv_field(t.eligible_cells),
        optional_csv_field(t.unknown_cells),
        optional_csv_field(t.affected_cells),
        optional_csv_field(t.area_km2),
        optional_csv_field(t.method.map(|m| m.label())),
        optional_csv_field(t.radius_m),
        optional_csv_field(
            study
                .map(|s| s.minimum_margin_db_tenths)
                .or(t.minimum_margin_db_tenths),
        ),
        optional_csv_field(t.missing_directions),
        t.population_status.label().into(),
        optional_csv_field(t.known_population),
        optional_csv_field(t.population_known_cells),
        optional_csv_field(t.population_missing_cells),
        t.facility_status.label().into(),
        optional_csv_field(t.facilities_total),
        optional_csv_field(t.facilities_unknown),
        optional_csv_field(t.facilities_affected),
        optional_csv_field(study.map(|s| match s.direction {
            super::sweep::ServiceDirection::TwoWay => "two_way",
            super::sweep::ServiceDirection::Uplink => "uplink",
            super::sweep::ServiceDirection::Downlink => "downlink",
        })),
        optional_csv_field(identity.and_then(|s| s.contributors.as_deref()).map(ids)),
        optional_csv_field(identity.map(|s| ids(&s.omitted_contributors))),
        optional_csv_field(t.extent.map(|b| b.min_lat)),
        optional_csv_field(t.extent.map(|b| b.min_lon)),
        optional_csv_field(t.extent.map(|b| b.max_lat)),
        optional_csv_field(t.extent.map(|b| b.max_lon)),
    ]
    .join(",")
}

/// One row per snapshot node, keyed by dense `NodeIx` (not project ID). Empty hop/backbone cells
/// mean unreachable.
pub fn export_connectivity_csv(result: &BackboneConnectivityResult) -> String {
    let mut csv = String::new();
    csv.push_str("node,downlink_reachable,uplink_reachable,two_way_reachable,hop_count_to_backbone,preferred_backbone\n");
    for s in &result.statuses {
        let hops = s
            .hop_count_to_backbone
            .map(|h| h.to_string())
            .unwrap_or_else(|| "".to_string());
        let pref = s
            .preferred_backbone
            .map(|p| p.to_string())
            .unwrap_or_else(|| "".to_string());
        csv.push_str(&format!(
            "{},{},{},{},{},{}\n",
            csv_field(s.node),
            csv_field(s.downlink_reachable),
            csv_field(s.uplink_reachable),
            csv_field(s.two_way_reachable),
            csv_field(hops),
            csv_field(pref)
        ));
    }
    csv
}

/// One row per node on the route. `edge` is the edge leaving that node (empty on the last row);
/// the route-wide metrics repeat on every row. `node`/`edge` are dense snapshot indices.
pub fn export_route_csv(result: &RouteResult) -> String {
    let mut csv = String::new();
    csv.push_str(
        "hop,node,edge,total_cost,bottleneck_margin_db,expected_reliability,total_latency_ms\n",
    );
    for (i, (&node, edge_opt)) in result
        .nodes
        .iter()
        .zip(result.edges.iter().map(Some).chain(std::iter::once(None)))
        .enumerate()
    {
        let edge_str = edge_opt
            .map(|e| e.to_string())
            .unwrap_or_else(|| "".to_string());
        csv.push_str(&format!(
            "{},{},{},{},{},{},{}\n",
            i,
            node,
            edge_str,
            result.total_cost,
            optional_csv_field(result.bottleneck_margin_db),
            optional_csv_field(result.expected_reliability),
            optional_csv_field(result.total_latency_ms)
        ));
    }
    csv
}

/// One row per articulation point, keyed by dense `NodeIx`.
pub fn export_articulation_points_csv(result: &ResilienceResult) -> String {
    let mut csv = String::new();
    csv.push_str("node,newly_disconnected_nodes,components_created,topology_impact_score\n");
    for ap in &result.articulation_points {
        csv.push_str(&format!(
            "{},{},{},{}\n",
            ap.node, ap.newly_disconnected_nodes, ap.components_created, ap.topology_impact_score
        ));
    }
    csv
}

/// A single-row summary of one node failure; `newly_disconnected_nodes` is a count, not a list.
/// Empty cells mean the measurement was unavailable.
pub fn export_node_failure_csv(result: &FailureImpactSummary) -> String {
    let mut csv = String::new();
    csv.push_str("failed_node,newly_disconnected_nodes,population_lost,coverage_cells_lost,redundancy_cells_lost\n");
    csv.push_str(&format!(
        "{},{},{},{},{}\n",
        result.failed_node,
        result.newly_disconnected_nodes.len(),
        optional_csv_field(result.population_lost),
        optional_csv_field(result.coverage_cells_lost),
        optional_csv_field(result.redundancy_cells_lost)
    ));
    csv
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::resilience::FailureImpactSummary;
    use crate::analysis::routing::RouteResult;

    #[test]
    fn route_export_leaves_unmodeled_metrics_empty() {
        let result = RouteResult {
            nodes: vec![0, 1],
            edges: vec![0],
            hop_count: 1,
            total_cost: 1.0,
            bottleneck_margin_db: None,
            bottleneck_goodput_bps: None,
            expected_reliability: None,
            total_latency_ms: None,
        };

        assert_eq!(
            export_route_csv(&result),
            "hop,node,edge,total_cost,bottleneck_margin_db,expected_reliability,total_latency_ms\n0,0,0,1,,,\n1,1,,1,,,\n"
        );
    }

    #[test]
    fn csv_fields_quote_commas_quotes_and_newlines() {
        assert_eq!(csv_field("a,\"b\"\nc"), "\"a,\"\"b\"\"\nc\"");
    }

    #[test]
    fn failure_export_leaves_unknown_measurements_empty() {
        let result = FailureImpactSummary {
            failed_node: 1,
            newly_disconnected_nodes: vec![2],
            population_lost: None,
            facilities_lost: Vec::new(),
            coverage_cells_lost: None,
            redundancy_cells_lost: None,
        };

        assert_eq!(
            export_node_failure_csv(&result),
            "failed_node,newly_disconnected_nodes,population_lost,coverage_cells_lost,redundancy_cells_lost\n1,1,,,\n"
        );
    }
}
