//! Moving the desktop application's live coverage controls to and from the
//! project-owned [`CoverageWorkspace`] that gets saved with the network.

use super::RidgeCastApp;
use super::units::UnitSystem;
pub use crate::coverage_workspace::{CoverageWorkspace, default_test_node};
use crate::graph::models::{HeightReference, NodeProfile, NodeType, ResolvedNodeProfile};
use crate::jobs::{CoverageMergeMode, CoverageMode};

pub(super) fn whole_hex_radius_bounds(
    units: UnitSystem,
    bounds_m: &std::ops::RangeInclusive<f64>,
) -> std::ops::RangeInclusive<u32> {
    let minimum = units.height_unit(*bounds_m.start()).ceil() as u32;
    let maximum = units.height_unit(*bounds_m.end()).floor() as u32;
    minimum..=maximum.max(minimum)
}

pub(super) fn whole_hex_radius(
    units: UnitSystem,
    bounds: &std::ops::RangeInclusive<u32>,
    radius_m: f64,
) -> u32 {
    (units.height_unit(radius_m).round() as u32).clamp(*bounds.start(), *bounds.end())
}

pub(crate) fn coverage_radio_is_eligible(node: &NodeProfile) -> bool {
    node.enabled && !node.hidden && node.node_type != NodeType::Marker
}

pub(super) fn coverage_test_radio_summary(
    radio: &ResolvedNodeProfile,
    mode: CoverageMode,
    height: &str,
) -> String {
    let mut summary = String::new();
    append_coverage_test_radio_summary(
        &mut summary,
        coverage_test_radio_rf_fields(radio, mode)
            .into_iter()
            .flatten(),
        &coverage_test_radio_height(radio, height),
    );
    summary
}

pub(super) fn coverage_test_radio_rf_fields(
    radio: &ResolvedNodeProfile,
    mode: CoverageMode,
) -> [Option<(&'static str, String)>; 4] {
    [
        (mode != CoverageMode::TxCoverage)
            .then(|| ("TX power", format!("{:.0} dBm", radio.tx_power_dbm))),
        (mode != CoverageMode::RxCoverage).then(|| {
            (
                "RX sensitivity",
                format!("{:.0} dBm", radio.rx_sensitivity_dbm),
            )
        }),
        Some(("Gain", format!("{:.1} dBi", radio.antenna_gain_dbi))),
        Some(("Loss", format!("{:.1} dB", radio.system_loss_db))),
    ]
}

pub(super) fn coverage_test_radio_height(radio: &ResolvedNodeProfile, height: &str) -> String {
    let reference = match radio.antenna_height_reference {
        HeightReference::Ground => "above ground",
        HeightReference::Surface => "above surface",
    };
    format!("{height} {reference}")
}

pub(super) fn append_coverage_test_radio_summary(
    summary: &mut String,
    rf_fields: impl IntoIterator<Item = (&'static str, impl AsRef<str>)>,
    height: &str,
) {
    for (label, value) in rf_fields {
        summary.push_str(label);
        summary.push(' ');
        summary.push_str(value.as_ref());
        summary.push_str(" · ");
    }
    summary.push_str(height);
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
    pub(super) camera: Option<super::ui::map_3d::CameraIntent>,
}

impl RidgeCastApp {
    pub(super) fn coverage_selection(&self) -> CoverageSelection {
        CoverageSelection {
            radios: self
                .selection
                .selected_nodes
                .iter()
                .filter_map(|id| self.mesh.get_node(*id))
                .filter(|node| coverage_radio_is_eligible(node))
                .count(),
            selected_node_count: self.selection.selected_nodes.len(),
            amateur_locations: self.amateur.selected_location_count(),
        }
    }

    pub(crate) fn effective_coverage_merge_mode(&self) -> CoverageMergeMode {
        let advanced = self
            .surface_level(super::UiSurface::CoveragePanel)
            .is_advanced();
        if self.coverage_settings.merge_mode == CoverageMergeMode::MaxFadeMargin {
            return CoverageMergeMode::MaxFadeMargin;
        }
        let radios = self
            .selection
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
            selected_node_count: self.selection.selected_nodes.len(),
            amateur_locations,
        }
        .effective(self.coverage_settings.merge_mode, advanced)
    }

    pub(crate) fn current_full_coverage(
        &self,
    ) -> Option<&super::coverage_report::CoverageReportSource> {
        self.coverage_reports.accepted_source().filter(|source| {
            full_rf_source_is_current(
                source.version,
                self.coverage_run.active_coverage_version,
                self.coverage_display.cache_complete
                    && self.coverage_run.has_received_first_chunk_for_version,
                self.coverage_run.display_preview,
            )
        })
    }

    /// Pin the accepted raw run even while automatic crop synchronization is
    /// pending. Archive workers must still check its live data and grid.
    pub(super) fn completed_service_coverage(
        &self,
    ) -> Option<&super::coverage_report::CoverageReportSource> {
        let source = self.current_full_coverage()?;
        let receipt = source.outcome.service?;
        // Service analysis validates the receipt against the project's saved radii.
        (receipt.version == source.version
            && receipt.cells == self.coverage_display.cache.len()
            && self.coverage_run.adaptive.published_ranges.is_empty()
            && !self.coverage_run.is_calculating_coverage
            && !self.coverage_run.canceled)
            .then_some(source)
    }

    /// UI counterpart to the worker's evidence::live_data. A pending crop
    /// refresh has no receipt yet, even when there is no map solve.
    pub(super) fn ready_service_data(&self) -> Option<[u64; 4]> {
        Some([
            self.terrain_manager.configuration_revision(),
            self.terrain_manager.terrain_data_version(),
            self.land_cover_manager.ready_data_revision()? as u64,
            crate::engine::itm_dsm::data_revision(),
        ])
    }

    pub(super) fn current_service_coverage(
        &self,
    ) -> Option<&super::coverage_report::CoverageReportSource> {
        self.service_coverage_at(self.ready_service_data()?)
    }

    pub(super) fn service_coverage_at(
        &self,
        live: [u64; 4],
    ) -> Option<&super::coverage_report::CoverageReportSource> {
        let source = self.completed_service_coverage()?;
        (source.outcome.service?.live_data == Some(live)).then_some(source)
    }

    /// Capture the active RF controls separately from the accepted run.
    /// Actual contributors are pinned by the run, never inferred from labels.
    pub(super) fn archive_request(&self) -> crate::headless::CoverageRequest {
        let settings = &self.coverage_settings;
        let mut request = crate::headless::CoverageRequest::new(settings.test_node.resolve(None));
        request.resolution_m = settings.hex_resolution_m;
        request.range_m = settings.range_m;
        request.algorithm = settings.algorithm;
        request.angular_resolution_deg = settings.angular_resolution_deg;
        request.mode = settings.mode;
        request.merge_mode = if settings.all_sites {
            self.current_full_coverage()
                .map_or(settings.merge_mode, |r| r.facts.merge_mode)
        } else {
            self.effective_coverage_merge_mode()
        };
        let unique = (request.merge_mode == CoverageMergeMode::UniqueCoverage)
            .then(|| self.selection.selected_nodes.iter().copied().next())
            .flatten();
        request.set_desktop_policy(
            self.global_snr_threshold,
            unique,
            self.land_cover_config.clone(),
        );
        request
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
                self.coverage_display
                    .processed_coverage_cache
                    .as_ref()
                    .unwrap_or(&self.coverage_display.cache),
            )
        }
    }

    fn coverage_edit(&self) -> super::CoverageEdit {
        super::CoverageEdit {
            workspace: self.coverage_workspace(),
            resolution_m: self.coverage_settings.hex_resolution_m,
            range_m: self.coverage_settings.range_m,
        }
    }
    /// Snapshots the workspace as the "before" state of an edit, unless one is already open.
    pub(crate) fn begin_coverage_edit(&mut self) {
        if self.coverage_settings.edit_baseline.is_none() {
            self.coverage_settings.edit_baseline =
                Some((self.network_document.revision, self.coverage_edit()));
        }
    }
    /// Capture one edit per pointer gesture, or per keyboard edit frame.
    pub(crate) fn observe_coverage_edit(&mut self, ui: &egui::Ui) {
        if self.coverage_settings.edit_baseline.is_none() {
            self.begin_coverage_edit();
        }
        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
        if !ui.ctx().input(|input| input.pointer.any_down()) {
            self.flush_coverage_edit();
        }
    }

    /// Closes the open edit: records one undo command if the workspace changed and saves.
    ///
    /// Fold automatic selection changes into the corresponding add or removal
    /// so a single undo restores the sites and their previous selection.
    pub(crate) fn flush_coverage_edit(&mut self) {
        let Some((revision, before)) = self.coverage_settings.edit_baseline.take() else {
            return;
        };
        let after = self.coverage_edit();
        self.mesh.config.coverage_workspace = Some(after.workspace.clone());
        if before != after {
            let missing_selected = before
                .workspace
                .selected_nodes
                .iter()
                .any(|id| self.mesh.get_node(*id).is_none());
            let mut selection_neutral = before.clone();
            selection_neutral.workspace.selected_nodes = after.workspace.selected_nodes.clone();
            selection_neutral.workspace.selection_order = after.workspace.selection_order.clone();
            let coupled_removal = missing_selected
                && selection_neutral == after
                && matches!(
                    self.history.undo_stack.last(),
                    Some(
                        super::NetworkCommand::NodeRemoved { .. }
                            | super::NetworkCommand::MultipleNodesRemoved(_)
                    )
                );
            // Add Node focuses its new selection during the same gesture.
            // Restore the old selection before undo removes those nodes. The
            // revision check keeps later independent selections separate.
            let coupled_add = revision != self.network_document.revision
                && selection_neutral == after
                && match self.history.undo_stack.last() {
                    Some(super::NetworkCommand::NodeAdded(n)) => {
                        after.workspace.selected_nodes == [n.id]
                    }
                    Some(super::NetworkCommand::MultipleNodesAdded(nodes)) => {
                        nodes.len() == after.workspace.selected_nodes.len()
                            && nodes.iter().all(|n| {
                                after.workspace.selected_nodes.binary_search(&n.id).is_ok()
                            })
                    }
                    _ => false,
                };
            let coverage = super::NetworkCommand::CoverageWorkspaceChanged { before, after };
            if coupled_removal {
                if let Some(removal) = self.history.undo_stack.pop() {
                    self.push_command(super::NetworkCommand::Compound(vec![coverage, removal]));
                }
            } else if coupled_add {
                if let Some(add) = self.history.undo_stack.pop() {
                    self.push_command(super::NetworkCommand::Compound(vec![add, coverage]));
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
        let mut selected_nodes: Vec<_> = self.selection.selected_nodes.iter().copied().collect();
        selected_nodes.sort_unstable();
        CoverageWorkspace {
            selected_nodes,
            selection_order: self.selection.selected_node_recency.clone(),
            algorithm: self.coverage_settings.algorithm,
            mode: self.coverage_settings.mode,
            merge_mode: self.coverage_settings.merge_mode,
            test_node: self.coverage_settings.test_node.clone(),
            land_cover: self.land_cover_config.clone(),
            angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
            threshold_db: self.global_snr_threshold,
            blur_radius: self.coverage_settings.blur_radius,
            min_cluster_size: self.coverage_settings.min_cluster_size,
            use_patterns: self.coverage_settings.use_patterns,
            opacity: self.coverage_settings.opacity,
            blend_mode: self.coverage_settings.blend_mode,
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
        self.selection.selected_nodes = saved
            .selected_nodes
            .into_iter()
            .filter(|id| self.mesh.get_node(*id).is_some())
            .collect();
        self.coverage_settings.algorithm = saved.algorithm;
        self.coverage_settings.mode = saved.mode;
        self.coverage_settings.merge_mode = saved.merge_mode;
        self.coverage_settings.test_node = saved.test_node;
        if self.local_data.restore_workspace_worldcover(
            &self.land_cover_manager,
            &self.land_cover_config.worldcover_sources,
            &saved.land_cover.worldcover_sources,
        ) && self.site_scan.start_time.is_some()
        {
            self.clear_site_finder_results();
        }
        self.land_cover_config = saved.land_cover;
        self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
        self.coverage_settings.angular_resolution_deg =
            saved.angular_resolution_deg.clamp(0.1, 45.0);
        self.global_snr_threshold = saved.threshold_db.clamp(-20.0, 50.0);
        self.coverage_settings.blur_radius = saved.blur_radius.min(20);
        self.coverage_settings.min_cluster_size = saved.min_cluster_size.clamp(1, 20);
        self.coverage_settings.use_patterns = saved.use_patterns;
        self.coverage_settings.opacity = saved.opacity.clamp(0.0, 1.0);
        self.coverage_settings.blend_mode = saved.blend_mode;
        // Matching node IDs in another project must not suppress the restore run.
        self.selection.prev_selected_nodes.clear();
        self.selection.selected_node_recency = saved
            .selection_order
            .into_iter()
            .filter(|id| self.selection.selected_nodes.contains(id))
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
