//! Moving the desktop application's live coverage controls to and from the
//! project-owned [`CoverageWorkspace`] that gets saved with the network.

use super::RidgeCastApp;
pub use crate::coverage_workspace::{CoverageWorkspace, default_test_node};
use crate::graph::models::{HeightReference, NodeProfile, NodeType, ResolvedNodeProfile};
use crate::jobs::{CoverageMergeMode, CoverageMode};

pub(crate) fn coverage_radio_is_eligible(node: &NodeProfile) -> bool {
    node.enabled && !node.hidden && node.node_type != NodeType::Marker
}

pub(super) fn coverage_test_radio_summary(
    radio: &ResolvedNodeProfile,
    mode: CoverageMode,
    height: &str,
) -> String {
    let direction = match mode {
        CoverageMode::TxCoverage => format!("RX sensitivity {:.0} dBm", radio.rx_sensitivity_dbm),
        CoverageMode::RxCoverage => format!("TX power {:.0} dBm", radio.tx_power_dbm),
        CoverageMode::TwoWayCoverage => format!(
            "TX power {:.0} dBm · RX sensitivity {:.0} dBm",
            radio.tx_power_dbm, radio.rx_sensitivity_dbm
        ),
    };
    let reference = match radio.antenna_height_reference {
        HeightReference::Ground => "above ground",
        HeightReference::Surface => "above surface",
    };
    format!(
        "{direction} · Gain {:.1} dBi · Loss {:.1} dB · {height} {reference}",
        radio.antenna_gain_dbi, radio.system_loss_db
    )
}

pub(super) struct CoverageSelection {
    pub(super) radios: usize,
    pub(super) selected_node_count: usize,
    pub(super) amateur_locations: usize,
}

impl CoverageSelection {
    pub(super) fn supports(&self, mode: CoverageMergeMode) -> bool {
        match mode {
            CoverageMergeMode::MaxFadeMargin => true,
            CoverageMergeMode::UniqueCoverage => {
                self.radios == 1 && self.selected_node_count == 1 && self.amateur_locations == 0
            }
            CoverageMergeMode::BestUnit | CoverageMergeMode::Redundancy => {
                self.radios + self.amateur_locations >= 2
            }
        }
    }

    pub(super) fn effective(
        &self,
        authored: CoverageMergeMode,
        advanced: bool,
    ) -> CoverageMergeMode {
        if (advanced || authored != CoverageMergeMode::UniqueCoverage) && self.supports(authored) {
            authored
        } else {
            CoverageMergeMode::MaxFadeMargin
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveCoverageOverlay {
    HeightImpact,
    PacketDelivery,
    Rf,
}

pub(crate) type GeographicBounds = (f64, f64, f64, f64);

pub(crate) struct FitCoverageJob {
    pub(super) cells: std::sync::Weak<Vec<super::HexCell>>,
    pub(super) thresholds: (f64, f64, CoverageMergeMode),
    pub(super) receiver: std::sync::mpsc::Receiver<Option<GeographicBounds>>,
}

impl RidgeCastApp {
    pub(super) fn coverage_selection(&self) -> CoverageSelection {
        CoverageSelection {
            radios: self
                .selected_nodes
                .iter()
                .filter_map(|id| self.mesh.get_node(*id))
                .filter(|node| coverage_radio_is_eligible(node))
                .count(),
            selected_node_count: self.selected_nodes.len(),
            amateur_locations: self.amateur.selected_location_count(),
        }
    }

    pub(crate) fn effective_coverage_merge_mode(&self) -> CoverageMergeMode {
        let advanced = self
            .surface_level(super::UiSurface::CoveragePanel)
            .is_advanced();
        if self.coverage_merge_mode == CoverageMergeMode::MaxFadeMargin {
            return CoverageMergeMode::MaxFadeMargin;
        }
        let radios = self
            .selected_nodes
            .iter()
            .filter_map(|id| self.mesh.get_node(*id))
            .filter(|node| coverage_radio_is_eligible(node))
            .take(2)
            .count();
        let amateur_locations = if radios < 2 {
            self.amateur.selected_location_count()
        } else {
            0
        };
        CoverageSelection {
            radios,
            selected_node_count: self.selected_nodes.len(),
            amateur_locations,
        }
        .effective(self.coverage_merge_mode, advanced)
    }

    pub(crate) fn current_full_coverage(
        &self,
    ) -> Option<&super::coverage_report::CoverageReportSource> {
        self.coverage_reports.accepted_source().filter(|source| {
            full_rf_source_is_current(
                source.version,
                self.active_coverage_version,
                self.coverage_cache_complete && self.has_received_first_chunk_for_version,
                self.coverage_display_preview,
            )
        })
    }

    pub(crate) fn active_coverage_overlay(&self) -> ActiveCoverageOverlay {
        self.coverage_map_layer().0
    }

    pub(crate) fn coverage_map_layer(
        &self,
    ) -> (ActiveCoverageOverlay, &std::sync::Arc<Vec<super::HexCell>>) {
        if self.height_study.show_impact {
            (
                ActiveCoverageOverlay::HeightImpact,
                &self.height_study.impact_cells,
            )
        } else if let Some(cells) = self
            .packet_delivery
            .active_overlay(self.packet_delivery_context())
        {
            (ActiveCoverageOverlay::PacketDelivery, cells)
        } else {
            (
                ActiveCoverageOverlay::Rf,
                self.processed_coverage_cache
                    .as_ref()
                    .unwrap_or(&self.coverage_cache),
            )
        }
    }

    /// Snapshots the workspace as the "before" state of an edit, unless one is already open.
    pub(crate) fn begin_coverage_edit(&mut self) {
        if self.coverage_edit_baseline.is_none() {
            self.coverage_edit_baseline = Some(self.coverage_workspace());
        }
    }
    /// Capture one edit per pointer gesture, or per keyboard edit frame.
    pub(crate) fn observe_coverage_edit(&mut self, ui: &egui::Ui) {
        if self.coverage_edit_baseline.is_none() {
            self.begin_coverage_edit();
        }
        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
        if !ui.ctx().input(|input| input.pointer.any_down()) {
            self.flush_coverage_edit();
        }
    }

    /// Closes the open edit: records one undo command if the workspace changed and saves.
    ///
    /// When the only difference is a selection that lost nodes to a just-pushed removal, the
    /// coverage change is folded into that removal so one undo restores both.
    pub(crate) fn flush_coverage_edit(&mut self) {
        let Some(before) = self.coverage_edit_baseline.take() else {
            return;
        };
        let after = self.coverage_workspace();
        self.mesh.config.coverage_workspace = Some(after.clone());
        if before != after {
            let missing_selected = before
                .selected_nodes
                .iter()
                .any(|id| self.mesh.get_node(*id).is_none());
            let mut selection_neutral = before.clone();
            selection_neutral.selected_nodes = after.selected_nodes.clone();
            selection_neutral.selection_order = after.selection_order.clone();
            let coupled_removal = missing_selected
                && selection_neutral == after
                && matches!(
                    self.undo_stack.last(),
                    Some(
                        super::NetworkCommand::NodeRemoved { .. }
                            | super::NetworkCommand::MultipleNodesRemoved(_)
                    )
                );
            let coverage = super::NetworkCommand::CoverageWorkspaceChanged { before, after };
            if coupled_removal {
                if let Some(removal) = self.undo_stack.pop() {
                    self.push_command(super::NetworkCommand::Compound(vec![coverage, removal]));
                }
            } else {
                self.push_command(coverage);
            }
            self.save_network();
        }
    }

    /// Builds the serializable workspace from the live controls; `selected_nodes` is sorted so
    /// equality comparisons don't depend on `HashSet` iteration order.
    pub(crate) fn coverage_workspace(&self) -> CoverageWorkspace {
        let mut selected_nodes: Vec<_> = self.selected_nodes.iter().copied().collect();
        selected_nodes.sort_unstable();
        CoverageWorkspace {
            selected_nodes,
            selection_order: self.selected_node_recency.clone(),
            algorithm: self.coverage_algorithm,
            mode: self.coverage_mode,
            merge_mode: self.coverage_merge_mode,
            test_node: self.test_node.clone(),
            land_cover: self.land_cover_config.clone(),
            angular_resolution_deg: self.coverage_angular_resolution_deg,
            threshold_db: self.global_snr_threshold,
            blur_radius: self.coverage_blur_radius,
            min_cluster_size: self.coverage_min_cluster_size,
            use_patterns: self.coverage_use_patterns,
            opacity: self.coverage_opacity,
            blend_mode: self.coverage_blend_mode,
        }
    }

    /// Applies the network's saved workspace (or defaults) to the live controls.
    ///
    /// Numeric fields are clamped and unknown node IDs dropped because the file may be hand-edited.
    pub(crate) fn restore_coverage_workspace(&mut self) {
        let saved = self
            .mesh
            .config
            .coverage_workspace
            .clone()
            .unwrap_or_default();
        self.selected_nodes = saved
            .selected_nodes
            .into_iter()
            .filter(|id| self.mesh.get_node(*id).is_some())
            .collect();
        self.coverage_algorithm = saved.algorithm;
        self.coverage_mode = saved.mode;
        self.coverage_merge_mode = saved.merge_mode;
        self.test_node = saved.test_node;
        self.land_cover_config = saved.land_cover;
        self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
        self.coverage_angular_resolution_deg = saved.angular_resolution_deg.clamp(0.1, 45.0);
        self.global_snr_threshold = saved.threshold_db.clamp(-20.0, 50.0);
        self.coverage_blur_radius = saved.blur_radius.min(20);
        self.coverage_min_cluster_size = saved.min_cluster_size.clamp(1, 20);
        self.coverage_use_patterns = saved.use_patterns;
        self.coverage_opacity = saved.opacity.clamp(0.0, 1.0);
        self.coverage_blend_mode = saved.blend_mode;
        // Matching node IDs in another project must not suppress the restore run.
        self.prev_selected_nodes.clear();
        self.selected_node_recency = saved
            .selection_order
            .into_iter()
            .filter(|id| self.selected_nodes.contains(id))
            .collect();
    }
}

pub(super) fn full_rf_source_is_current(
    source_version: u64,
    active_version: u64,
    complete: bool,
    preview: bool,
) -> bool {
    source_version == active_version && complete && !preview
}
