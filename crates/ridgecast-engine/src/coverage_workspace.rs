//! Small project-owned coverage state. Numeric grids live in the disposable cache.
use crate::display::OverlayBlendMode;
use crate::engine::landcover::LandCoverConfig;
use crate::graph::models::{NodeId, NodeProfile};
use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CoverageWorkspace {
    pub selected_nodes: Vec<NodeId>,
    /// The app's selection-recency list, persisted so it survives reload.
    pub selection_order: Vec<NodeId>,
    pub algorithm: CoverageAlgorithm,
    pub mode: CoverageMode,
    pub merge_mode: CoverageMergeMode,
    pub test_node: NodeProfile,
    pub land_cover: LandCoverConfig,
    pub angular_resolution_deg: f64,
    pub threshold_db: f64,
    pub blur_radius: usize,
    pub min_cluster_size: usize,
    pub use_patterns: bool,
    pub opacity: f32,
    pub blend_mode: OverlayBlendMode,
}

impl Default for CoverageWorkspace {
    fn default() -> Self {
        Self {
            selected_nodes: Vec::new(),
            selection_order: Vec::new(),
            algorithm: CoverageAlgorithm::VertexGrid,
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            test_node: default_coverage_test_node(),
            land_cover: LandCoverConfig::default(),
            angular_resolution_deg: 1.0,
            threshold_db: 0.0,
            blur_radius: 1,
            min_cluster_size: 1,
            use_patterns: false,
            opacity: 1.0,
            blend_mode: OverlayBlendMode::default(),
        }
    }
}

impl CoverageWorkspace {
    /// True when the two workspaces would produce the same propagation results. Display-only
    /// fields (opacity, blend, blur, min cluster) are ignored so restyling does not recompute.
    pub fn same_calculation(&self, other: &Self) -> bool {
        // Also used under the archive publication lock. Avoid cloning a
        // potentially large radio profile or allocating a second selection.
        self.selected_nodes == other.selected_nodes
            && self.selection_order == other.selection_order
            && self.algorithm == other.algorithm
            && self.mode == other.mode
            && self.merge_mode == other.merge_mode
            && self.test_node == other.test_node
            && self.land_cover == other.land_cover
            && self.angular_resolution_deg == other.angular_resolution_deg
            && self.threshold_db == other.threshold_db
            && self.use_patterns == other.use_patterns
    }
}

/// The waist-height pocket radio evaluated at each cell in the Coverage workbench.
pub fn default_coverage_test_node() -> NodeProfile {
    NodeProfile {
        rx_sensitivity_dbm: Some(-105.0),
        antenna_height_agl: Some(0.9144), // 3 ft
        system_loss_db: Some(0.0),
        ..default_test_node()
    }
}

/// The generic handheld template for virtual radio endpoints. Its deterministic ID
/// also gives saved Coverage workspaces a stable test-node identity.
pub fn default_test_node() -> NodeProfile {
    NodeProfile {
        id: crate::graph::models::deterministic_id("TEST_NODE"),
        name: "Test Node".to_string(),
        hidden: true,
        tx_power_dbm: Some(22.0),
        rx_sensitivity_dbm: Some(-100.0),
        antenna_gain_dbi: Some(0.0),
        antenna_height_agl: Some(1.5),
        system_loss_db: Some(2.0),
        coverage_resolution_m: 10.0,
        ..NodeProfile::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_coverage_workspaces_model_a_waist_height_pocket_node() {
        let radio = CoverageWorkspace::default().test_node.resolve(None);
        assert_eq!(radio.tx_power_dbm, 22.0);
        assert_eq!(radio.rx_sensitivity_dbm, -105.0);
        assert_eq!(radio.antenna_gain_dbi, 0.0);
        assert_eq!(radio.antenna_height_agl, 0.9144);
        assert_eq!(radio.system_loss_db, 0.0);
    }

    #[test]
    fn old_network_has_no_selection_and_partial_workspace_uses_defaults() {
        let config: crate::graph::routing::NetworkConfig = serde_json::from_str("{}").unwrap();
        assert!(config.coverage_workspace.is_none());
        let saved: CoverageWorkspace = serde_json::from_str(r#"{"selected_nodes":[1,3]}"#).unwrap();
        assert_eq!(saved.selected_nodes, vec![1, 3]);
        assert_eq!(saved.test_node, default_coverage_test_node());
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.config.coverage_workspace = Some(saved.clone());
        let encoded = serde_json::to_string(&mesh.to_state()).unwrap();
        let restored =
            crate::graph::routing::MeshNetwork::from_state(serde_json::from_str(&encoded).unwrap());
        assert_eq!(restored.config.coverage_workspace, Some(saved));
    }

    #[test]
    fn persisted_vector_layers_survive_network_round_trip() {
        let json = r#"{"nodes":[],"links":[],"config":{"vector_overlays":[{"id":"v1","name":"Survey","enabled":false,"storage_mode":"Embedded","stroke_color":[1,2,3,4],"stroke_width":3.0,"fill_color":[5,6,7,8],"features":[{"name":"Site","geometry":{"Point":{"lat":40.0,"lon":-105.0}}}]}]}}"#;
        let (network, _) = crate::network_file::deserialize_network_state(json, true).unwrap();
        let encoded =
            crate::network_file::serialize_network_state(&network.to_state(), true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["config"]["vector_overlays"][0]["name"], "Survey");
        assert_eq!(value["config"]["vector_overlays"][0]["enabled"], false);
    }

    #[test]
    fn visual_workspace_edits_do_not_invalidate_rf_but_radio_edits_do() {
        let original = CoverageWorkspace::default();
        let mut display = original.clone();
        display.opacity = 0.4;
        display.blur_radius = 4;
        display.min_cluster_size = 3;
        assert!(original.same_calculation(&display));
        for change in 0..6 {
            let mut radio = original.clone();
            match change {
                0 => radio.test_node.antenna_height_agl = Some(12.0),
                1 => radio.test_node.coverage_range_m = Some(1234.0),
                2 => radio.test_node.coverage_resolution_m = 100.0,
                3 => radio.selected_nodes = vec![1],
                4 => radio.mode = CoverageMode::RxCoverage,
                _ => radio.threshold_db += 2.0,
            }
            assert!(!original.same_calculation(&radio));
        }
    }
}
