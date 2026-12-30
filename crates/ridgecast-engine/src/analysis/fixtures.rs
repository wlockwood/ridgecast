//! Hand-built graph fixtures for analysis unit tests.
//!
//! These construct a [`NetworkSnapshot`] directly rather than going through a
//! `MeshNetwork`, so topology tests stay independent of propagation, terrain,
//! and the project model. Margins default to a comfortably usable value; tests
//! that care about a policy floor set their own.

use std::sync::Arc;

use super::snapshot::{
    AnalysisEdge, AnalysisNode, EdgeIx, LinkPolicy, NetworkSnapshot, NodeIx, ScenarioRevision,
};

/// Fade margin given to a fixture link unless the test asks for another value.
pub const DEFAULT_MARGIN_DB: f32 = 20.0;

/// A single hub serves the entire three-cell study until it fails.
pub fn three_cell_failure(weights: [Option<f64>; 3]) -> super::service::ServiceImpactSummary {
    use super::{
        coverage::CoverageIndex,
        jobs::CancellationToken,
        population_weights::PopulationWeights,
        service::{ServiceInputs, ServiceScenario, calculate_failure_impact},
    };
    let mut index = CoverageIndex::new_empty(ScenarioRevision(1), 1, 3);
    for cell in 0..3 {
        Arc::get_mut(&mut index.two_way_masks[0])
            .unwrap()
            .set_bit(cell);
    }
    index.downlink_masks = Some(index.two_way_masks.clone());
    index.uplink_masks = Some(index.two_way_masks.clone());
    let population = PopulationWeights::fixture(weights.to_vec());
    calculate_failure_impact(
        0,
        vec![],
        &ServiceInputs {
            facilities: None,
            scenario: ServiceScenario {
                baseline_connected: &[true],
                surviving_connected: &[false],
            },
            coverage_index: Some(&index),
            population: Some(&population),
            include_redundancy: true,
        },
        &CancellationToken::new(),
    )
    .unwrap()
}

/// Incremental builder for a synthetic snapshot.
pub struct SnapshotBuilder {
    names: Vec<String>,
    backbone: Vec<bool>,
    risk_groups: Vec<Vec<String>>,
    edges: Vec<(NodeIx, NodeIx, f32)>,
    latency_modeled: bool,
}

impl SnapshotBuilder {
    /// Starts a graph whose nodes are named `n0..n{count-1}`.
    pub fn with_nodes(count: usize) -> Self {
        Self {
            names: (0..count).map(|i| format!("n{i}")).collect(),
            backbone: vec![false; count],
            risk_groups: vec![Vec::new(); count],
            edges: Vec::new(),
            latency_modeled: true,
        }
    }

    /// Marks a node as part of the intended backbone.
    pub fn backbone(mut self, node: NodeIx) -> Self {
        self.backbone[usize::from(node)] = true;
        self
    }

    /// Puts a node in a failure domain.
    pub fn risk(mut self, node: NodeIx, group: &str) -> Self {
        self.risk_groups[usize::from(node)].push(group.to_string());
        self
    }

    /// Adds one directed edge.
    pub fn directed(mut self, from: NodeIx, to: NodeIx, margin_db: f32) -> Self {
        self.edges.push((from, to, margin_db));
        self
    }

    /// Adds both directions of a link at the same margin.
    pub fn mutual(self, a: NodeIx, b: NodeIx) -> Self {
        self.mutual_at(a, b, DEFAULT_MARGIN_DB)
    }

    /// Adds both directions of a link at a chosen margin.
    pub fn mutual_at(self, a: NodeIx, b: NodeIx, margin_db: f32) -> Self {
        self.directed(a, b, margin_db).directed(b, a, margin_db)
    }

    /// Adds mutual links along a sequence of nodes.
    pub fn chain_through(mut self, path: &[NodeIx]) -> Self {
        for pair in path.windows(2) {
            self = self.mutual(pair[0], pair[1]);
        }
        self
    }

    /// Removes the fixture's default 1 ms-per-hop latency model (every edge is built with
    /// `latency_ms = 1.0`; this only clears the snapshot's `latency_modeled` flag).
    pub fn without_latency_model(mut self) -> Self {
        self.latency_modeled = false;
        self
    }

    /// Finishes the snapshot with the builder's invariants: node project IDs equal their
    /// indices, the dense pair table is always built, adjacency is sorted by far endpoint, and
    /// declaring the same directed pair twice panics.
    pub fn build(self) -> NetworkSnapshot {
        let node_count = self.names.len();
        let nodes: Vec<AnalysisNode> = (0..node_count)
            .map(|i| AnalysisNode {
                node_type: Default::default(),
                radio: Default::default(),
                ix: i as NodeIx,
                project_id: i as crate::graph::models::NodeId,
                display_name: self.names[i].clone(),
                enabled: true,
                is_marker: false,
                is_backbone: self.backbone[i],
                shared_risk_groups: Arc::from(self.risk_groups[i].clone()),
            })
            .collect();

        let mut edge_by_pair = vec![None; node_count * node_count];
        let mut edges = Vec::with_capacity(self.edges.len());
        for (from, to, margin_db) in self.edges {
            let offset = usize::from(from) * node_count + usize::from(to);
            assert!(
                edge_by_pair[offset].is_none(),
                "fixture declares {from} -> {to} twice"
            );
            let ix = edges.len() as EdgeIx;
            edge_by_pair[offset] = Some(ix);
            edges.push(AnalysisEdge {
                ix,
                from,
                to,
                rx_power_dbm: -90.0 + margin_db,
                rx_margin_db: margin_db,
                // A fixture is a topology statement, so links are reliable
                // unless a test deliberately lowers the margin and supplies its
                // own probability expectations.
                success_probability: 1.0,
                phy_rate_bps: 1_000_000.0,
                protocol_efficiency: 1.0,
                latency_ms: 1.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::from(Vec::new()),
            });
        }

        let mut outgoing: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
        let mut incoming: Vec<Vec<EdgeIx>> = vec![Vec::new(); node_count];
        for edge in &edges {
            outgoing[usize::from(edge.from)].push(edge.ix);
            incoming[usize::from(edge.to)].push(edge.ix);
        }
        for list in outgoing.iter_mut() {
            list.sort_by_key(|&e| (edges[e as usize].to, e));
        }
        for list in incoming.iter_mut() {
            list.sort_by_key(|&e| (edges[e as usize].from, e));
        }

        NetworkSnapshot {
            revision: ScenarioRevision(1),
            node_project_ids: Arc::from(nodes.iter().map(|n| n.project_id).collect::<Vec<_>>()),
            nodes: Arc::from(nodes),
            edges: Arc::from(edges),
            outgoing: Arc::from(outgoing.into_iter().map(Arc::from).collect::<Vec<_>>()),
            incoming: Arc::from(incoming.into_iter().map(Arc::from).collect::<Vec<_>>()),
            edge_by_pair: Arc::from(edge_by_pair),
            latency_modeled: self.latency_modeled,
        }
    }
}

/// A policy that accepts every fixture edge.
pub fn any_link() -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: i16::MIN,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// A policy that requires `margin_db` of fade margin.
pub fn at_least(margin_db: f32) -> LinkPolicy {
    LinkPolicy {
        minimum_margin_db_tenths: (margin_db * 10.0).round() as i16,
        minimum_success_ppm: 0,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    }
}

/// One node, node 0 is the backbone.
pub fn single_node() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(1).backbone(0).build()
}

/// `0 -> 1` only. Node 0 is the backbone, so node 1 is downlink-reachable but
/// cannot reach back.
pub fn two_node_one_way() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(2)
        .backbone(0)
        .directed(0, 1, DEFAULT_MARGIN_DB)
        .build()
}

/// `0 <-> 1`, node 0 is the backbone.
pub fn two_node_mutual() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(2)
        .backbone(0)
        .mutual(0, 1)
        .build()
}

/// `0 - 1 - 2 - 3 - 4`. Every interior node is an articulation point.
pub fn chain(len: usize) -> NetworkSnapshot {
    let path: Vec<NodeIx> = (0..len as NodeIx).collect();
    SnapshotBuilder::with_nodes(len)
        .backbone(0)
        .chain_through(&path)
        .build()
}

/// A cycle of `len` nodes. No articulation points.
pub fn ring(len: usize) -> NetworkSnapshot {
    let mut path: Vec<NodeIx> = (0..len as NodeIx).collect();
    path.push(0);
    SnapshotBuilder::with_nodes(len)
        .backbone(0)
        .chain_through(&path)
        .build()
}

/// Node 0 at the center with `spokes` leaves. Only the center is critical.
pub fn star(spokes: usize) -> NetworkSnapshot {
    let mut builder = SnapshotBuilder::with_nodes(spokes + 1).backbone(0);
    for leaf in 1..=spokes as NodeIx {
        builder = builder.mutual(0, leaf);
    }
    builder.build()
}

/// `0 - 1 - 3` and `0 - 2 - 3`: two edge- and node-disjoint routes from 0 to 3.
pub fn diamond() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(0, 2)
        .mutual(1, 3)
        .mutual(2, 3)
        .build()
}

/// A diamond whose two middle nodes sit on the same tower, so the routes are
/// graph-disjoint but not risk-disjoint.
pub fn diamond_one_shared_risk() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .risk(1, "tower:beacon")
        .risk(2, "tower:beacon")
        .mutual(0, 1)
        .mutual(0, 2)
        .mutual(1, 3)
        .mutual(2, 3)
        .build()
}

/// `0 <-> 1` and a separate `2 <-> 3`. Node 0 is the only backbone, so 2 and 3
/// are unreachable no matter how well connected they are to each other.
pub fn two_components() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(2, 3)
        .build()
}

/// A mesh where 1 -> 2 is usable but 2 -> 1 is not, so the mutual graph and the
/// directed graph disagree.
pub fn asymmetric_mesh() -> NetworkSnapshot {
    SnapshotBuilder::with_nodes(4)
        .backbone(0)
        .mutual(0, 1)
        .mutual(0, 2)
        .directed(1, 2, DEFAULT_MARGIN_DB)
        .mutual(2, 3)
        .build()
}

/// A flat synthetic DEM and uniform population across both sites. Only
/// the first site has a backbone path. No downloads or saved projects.
pub fn service_report_network(
    session: &mut crate::headless::Session,
    engine: &crate::headless::Engine,
) {
    assert!(engine.is_offline());
    let dem = engine
        .terrain()
        .cache_dir()
        .join("3dep13/USGS_13_n44w079.tif");
    std::fs::create_dir_all(dem.parent().unwrap()).unwrap();
    tiff::encoder::TiffEncoder::new(std::fs::File::create(dem).unwrap())
        .unwrap()
        .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
        .unwrap()
        .write_data(&[120.; 4])
        .unwrap();
    engine
        .terrain()
        .update_config(crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        });
    assert_eq!(engine.terrain().get_elevation_blocking(43.25, -78.75), 120.);
    engine.set_land_cover_config(crate::engine::landcover::LandCoverConfig {
        enabled: false,
        ..Default::default()
    });
    let pop = engine
        .cache_root()
        .join("population/usa_ppp_2020_UNadj_constrained.tif");
    {
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(pop).unwrap()).unwrap();
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(100, 100)
            .unwrap();
        image
            .encoder()
            .write_tag(tiff::tags::Tag::ModelPixelScaleTag, &[0.001, 0.001, 0.][..])
            .unwrap();
        image
            .encoder()
            .write_tag(
                tiff::tags::Tag::ModelTiepointTag,
                &[0., 0., 0., -78.8, 43.3, 0.][..],
            )
            .unwrap();
        image.write_data(&[12.; 10000]).unwrap();
    }
    assert!(engine.population().load_cached_country("USA"));
    for id in [3, 7] {
        session.mesh.add_node(crate::graph::models::NodeProfile {
            id,
            enabled: true,
            is_backbone: id == 3,
            lat: 43.25,
            lon: -78.75,
            coverage_resolution_m: 50.,
            ..Default::default()
        });
    }
    session.mesh.links_inputs = Some("synthetic".into());
}

pub fn service_report_run(
    session: &crate::headless::Session,
    engine: &crate::headless::Engine,
    radius: f64,
    only_candidate: bool,
) -> crate::headless::CoverageArtifact {
    use crate::headless::*;
    let mut request = CoverageRequest::new(link::default_receiver());
    request.mode = crate::jobs::CoverageMode::TwoWayCoverage;
    request.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
    request.resolution_m = radius;
    request.range_m = 1000.;
    if only_candidate {
        request.transmitters = vec![CoverageTransmitter::Node(7)];
    }
    let (_, artifact) = coverage::run_artifact(
        engine,
        session,
        &request,
        &JobContext::standalone("service", "Synthetic study"),
    )
    .unwrap();
    assert_eq!(artifact.resolution_m, radius);
    assert!(!artifact.cells.is_empty());
    assert!(
        artifact
            .provenance
            .as_ref()
            .unwrap()
            .outcome
            .unwrap()
            .service
            .is_some()
    );
    artifact
}

/// Exercise one known service loss alongside an unevaluated return path.
/// The other site still has both margins but no backbone path.
pub fn service_report_partial(artifact: &mut crate::headless::CoverageArtifact) {
    let details = artifact.cells[0].best_unit.as_mut().unwrap();
    let path = details
        .directional_margins
        .iter_mut()
        .find(|path| details.nodes[path.node_index as usize].id == 3)
        .unwrap();
    assert!(path.rx_margin_db.take().is_some());
    artifact
        .provenance
        .as_mut()
        .unwrap()
        .outcome
        .as_mut()
        .unwrap()
        .unavailable_paths += 1;
}

pub fn assert_service_report_parity(value: &serde_json::Value) {
    let study = &value["service_study"];
    assert_eq!(study["schema"], 2);
    assert_eq!(study["contributors"], serde_json::json!([3, 7]));
    assert_eq!(study["direction"], "downlink");
    assert_eq!(study["minimum_margin_db_tenths"], 25);
    assert_eq!(study["receipt"]["radius_m"], 100.);
    assert_eq!(study["missing_directions"], 1);
    let row = value["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["node_id"] == 3)
        .unwrap();
    assert_eq!(row["population_lost"], serde_json::Value::Null);
    assert_eq!(row["coverage_cells_lost"], serde_json::Value::Null);
    assert_eq!(row["service"]["unknown_cells"], 1);
    assert_eq!(row["service"]["coverage_status"], "partial");
    assert_eq!(row["service"]["population_status"], "partial");
    assert!(row["service"]["known_population"].as_f64().unwrap() > 0.);
}

#[test]
fn connected_service_roles_validate_authored_membership() {
    use super::{
        builder::{SnapshotOptions, build_snapshot},
        service_policy::{ServicePolicy, service_members},
        sweep::ServiceDirection,
    };
    use crate::graph::{
        models::{NodeProfile, NodeType},
        routing::MeshNetwork,
    };
    let mut mesh = MeshNetwork::new();
    for (id, node_type) in [(72, NodeType::Repeater), (11, NodeType::User)] {
        mesh.add_node(NodeProfile {
            id,
            node_type,
            ..Default::default()
        });
    }
    let (graph, _) = build_snapshot(&mesh, &SnapshotOptions::default());
    assert_eq!(graph.nodes[0].node_type, NodeType::User);
    let mut policy = ServicePolicy::mesh(vec![72], ServiceDirection::TwoWay, any_link());
    assert_eq!(
        service_members(&graph, &[true; 2], &policy)
            .unwrap()
            .connected,
        [false, true]
    );
    assert!(service_members(&graph, &[true], &policy).is_err());
    assert!(service_members(&graph, &[true; 3], &policy).is_err());
    for hubs in [vec![1], vec![11, 11], vec![11, 72, 99]] {
        policy.hubs = hubs;
        assert!(service_members(&graph, &[true; 2], &policy).is_err());
    }
}

/// Full study with one person per cell and one clinic, for comparison and outage tests.
#[cfg(test)]
pub fn comparison_inputs(
    snapshot: NetworkSnapshot,
    cells: &[crate::jobs::HexCell],
    serving_sites: Vec<NodeIx>,
) -> super::comparison::ComparisonInputs<'_> {
    use super::{
        comparison::ComparisonInputs,
        evidence::{CoverageEvidence, CoverageNeed, CoverageSource},
        facilities::{FacilityCoverage, FacilityIndex},
        jobs::CancellationToken,
        population_weights::PopulationWeights,
        service_policy::ServicePolicy,
        sweep::ServiceDirection,
    };
    use crate::jobs::*;
    let policy = ServicePolicy::mesh(vec![0], ServiceDirection::TwoWay, at_least(0.));
    let need = CoverageNeed {
        version: 1,
        input_digest: [1; 32],
        contributors: snapshot.node_project_ids.clone(),
    };
    let source = CoverageSource {
        version: 1,
        contributors: need.contributors.clone(),
        mode: CoverageMode::TwoWayCoverage,
        merge: CoverageMergeMode::MaxFadeMargin,
        radius_m: 100.,
        outcome: CoverageOutcome {
            unavailable_paths: cells
                .iter()
                .flat_map(|c| &c.best_unit.as_ref().unwrap().directional_margins)
                .map(|p| {
                    usize::from(p.tx_margin_db.is_none()) + usize::from(p.rx_margin_db.is_none())
                })
                .sum(),
            service: Some(ServiceReceipt {
                schema: 2,
                version: 1,
                input_digest: need.input_digest,
                data_digest: [2; 32],
                method: CoverageAlgorithm::VertexGrid,
                requested_radius_m: 100.,
                radius_m: 100.,
                cells: cells.len(),
                live_data: None,
            }),
            ..Default::default()
        },
    };
    let mut coverage = CoverageEvidence::build(
        source,
        cells,
        &snapshot,
        &policy.links,
        None,
        &CancellationToken::new(),
    )
    .unwrap();
    coverage.domain.grid.population = Some(PopulationWeights::fixture(vec![Some(1.); cells.len()]));
    ComparisonInputs {
        snapshot,
        policy,
        need,
        coverage,
        link_receipt: Some(super::comparison::LinkReceipt {
            data_digest: [2; 32],
            retention_cutoff_db: -100.,
            checked_directions: 0,
        }),
        link_inputs: Some("current".into()),
        expected_link_inputs: "current".into(),
        proposals: vec![],
        facilities: Some(FacilityIndex {
            facilities: vec![FacilityCoverage {
                id: "clinic".into(),
                graph_attachment: false,
                name: "Clinic".into(),
                serving_sites,
                unknown_sites: vec![],
                unavailable_reason: None,
            }],
        }),
    }
}
