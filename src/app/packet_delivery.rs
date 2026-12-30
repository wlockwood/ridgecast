//! Packet Delivery probability analysis and project traffic simulation.
//!
//! Traffic Simulation uses the project radios and terrain on a worker.
//! Its docked controls and event highlights share the existing map.
//!
//! Lets the user originate a packet at any map point (with configurable radio parameters) or an
//! existing node and estimate end-to-end delivery across three scopes:
//! - Network-Wide Map: combined RX probability at every covered hexel within existing repeater range
//! - Two-Point Single Target Point: combined RX probability at a point (plus optional direct path)
//! - Two-Point Target Circle: combined RX probability and statistics across all hexels inside a circle

mod controller;
mod reports;
mod result_tabs;
mod routes;
mod simulation;
mod state;
#[cfg(test)]
mod tests;
mod traffic_window;
mod window;
mod worker;

use crate::analysis::builder::SuccessProbabilityModel;
use crate::analysis::packet_delivery::{
    HexelDeliverySummary, IngressObservation, PacketOriginInput, PointDeliveryOutcome,
    RelayReachabilityResult,
};
use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::LandCoverConfig;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{NodeId, NodeProfile};
use crate::graph::routing::MeshNetwork;
pub(crate) use reports::build_csv_report;
use routes::PacketRoutes;
pub(crate) use state::PacketDeliveryState;
use std::sync::{Arc, Weak};
pub(crate) use worker::PacketWorkerMessage;

/// Scope of stage-3 delivery evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PacketDeliveryScope {
    #[default]
    NetworkWide,
    SingleTargetPoint,
    TargetCircle,
}

impl PacketDeliveryScope {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NetworkWide => "Network-Wide Map",
            Self::SingleTargetPoint => "Two-Point: Single Point",
            Self::TargetCircle => "Two-Point: Target Circle",
        }
    }

    pub(crate) fn tooltip(self) -> &'static str {
        match self {
            Self::NetworkWide => {
                "Map the chance that packets from the origin arrive via reachable repeaters."
            }
            Self::SingleTargetPoint => {
                "Estimate the chance that packets reach one location or node. You can include a direct path."
            }
            Self::TargetCircle => {
                "Estimate delivery across a circle you choose. Includes areas the packet cannot reach."
            }
        }
    }
}

/// Whether an endpoint (Origin or Single Target Point) is an arbitrary map point or an existing node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EndpointMode {
    #[default]
    VirtualMapPoint,
    ExistingNode,
}

/// Interactive map-picking or circle-drawing state driven from the map pane.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum PacketMapInteraction {
    #[default]
    None,
    PickOrigin,
    PickTargetPoint,
    PickTrafficSender,
    PickTrafficRecipient,
    DrawTargetCircle {
        center: Option<(f64, f64)>,
        dragging: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PacketResultTab {
    #[default]
    Summary,
    Routes,
    IngressAndNodes,
    Repeaters,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasteTarget {
    Origin,
    TargetPoint,
    CircleCenter,
}

type ClipboardPasteMessage = (PasteTarget, Result<(f64, f64), String>);

/// Frozen configuration used by a run (and retained with results for staleness checks & JSON export).
#[derive(Clone, Debug)]
pub(crate) struct PacketDeliveryRunConfig {
    pub(crate) scope: PacketDeliveryScope,
    pub(crate) topology_revision: u64,
    terrain: Weak<TerrainManager>,
    terrain_revision: u64,
    worldcover_revision: u64,
    population_identity: [u8; 32],
    pub(crate) propagation: PropagationSettings,
    pub(crate) frequency_mhz: f64,
    pub(crate) minimum_margin_db: f32,
    pub(crate) minimum_success_prob: f32,
    pub(crate) prob_model: SuccessProbabilityModel,
    pub(crate) origin: PacketOriginInput,
    pub(crate) origin_coords: (f64, f64),
    pub(crate) origin_tx_power_dbm: f64,
    pub(crate) origin_gain_dbi: f64,
    pub(crate) origin_height_agl_m: f64,
    pub(crate) target_point: Option<(f64, f64, String)>,
    pub(crate) target_node_id: Option<NodeId>,
    pub(crate) circle: Option<(f64, f64, f64)>,
    pub(crate) include_direct_path: bool,
    pub(crate) coverage_range_m: f64,
    pub(crate) land_cover: LandCoverConfig,
    pub(crate) ambient_noise: AmbientNoiseConfig,
    pub(crate) used_coverage_test_radio: bool,
    captured_test_node: NodeProfile,
    virtual_origin_radio: Option<NodeProfile>,
    custom_target_radio: Option<NodeProfile>,
    requested_grid_radius_m: Option<f64>,
}

#[derive(Clone, Copy)]
pub(crate) struct PacketDeliveryContext<'a> {
    mesh: &'a MeshNetwork,
    terrain: &'a Arc<TerrainManager>,
    worldcover_revision: u64,
    population_identity: [u8; 32],
    propagation: &'a PropagationSettings,
    coverage_range_m: f64,
    land_cover: &'a LandCoverConfig,
    test_node: &'a NodeProfile,
}

/// Complete computed outcome stored for UI presentation and hover tooltip breakdown.
pub(crate) struct PacketDeliveryUiResult {
    pub(crate) config: PacketDeliveryRunConfig,
    pub(crate) ingress: Vec<IngressObservation>,
    pub(crate) reachability: RelayReachabilityResult,
    pub(crate) point_outcome: Option<PointDeliveryOutcome>,
    pub(crate) hex_summary: Option<HexelDeliverySummary>,
    routes: Option<PacketRoutes>,
    pub(crate) warnings: Vec<String>,
    pub(crate) duration_ms: u64,
    pub(crate) csv_report: Arc<String>,
    pub(crate) json_report: Arc<String>,
}
