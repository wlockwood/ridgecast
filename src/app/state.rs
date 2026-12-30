//! Session state grouped by workflow. Saved settings and network records keep their own types.

use super::*;

pub(super) struct Selection {
    pub(super) selected_nodes: std::collections::HashSet<crate::graph::models::NodeId>,
    pub(super) prev_selected_nodes: std::collections::HashSet<crate::graph::models::NodeId>,
    /// Current selected nodes ordered from earliest to most recently selected.
    pub(super) selected_node_recency: Vec<crate::graph::models::NodeId>,
    pub(super) prev_selected_hams: std::collections::HashSet<i64>,
}

pub(super) struct NodeEditing {
    /// (original id, editor working copy, last state synced with the mesh).
    /// The third element lets the edit window distinguish its own edits from
    /// external changes to the node (drag, reset buttons, undo) so it can
    /// adopt them instead of clobbering the mesh with a stale copy.
    pub(super) editing_node: Option<(crate::graph::models::NodeId, NodeProfile, NodeProfile)>,
    /// The node's profile as the single-node editor found it, kept outside
    /// `editing_node` because the map can close or retarget that editor after
    /// the window has already drawn for the frame. Everything one editing
    /// session writes through then still commits as a single undo entry.
    pub(super) node_edit_baseline: Option<(crate::graph::models::NodeId, NodeProfile)>,
    pub(super) node_attribute_edit:
        Option<crate::app::ui::windows::node_attributes::NodeAttributeEdit>,
    /// The system table as the Systems Manager found it. That window writes
    /// straight through to the mesh, so this is what a run of edits in it is
    /// measured against when the interaction settles.
    pub(super) systems_edit_baseline:
        Option<Arc<std::collections::HashMap<String, crate::graph::models::SystemProfile>>>,
    /// Working state of the bulk (multi-node) editor, if it is open. Unlike the
    /// single-node editor this never writes through live: the batch is applied
    /// as one undoable command when the user confirms it.
    pub(super) bulk_editing_nodes: Option<crate::app::ui::windows::BulkNodeEdit>,
    pub(super) node_editor_new_group_draft: String,
}

pub(super) struct LinkInspection {
    pub(super) evaluate_link: Option<(
        crate::graph::models::NodeId,
        crate::graph::models::NodeId,
        Option<Arc<LinkEvaluation>>,
    )>,
    pub(super) hovered_link: Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    /// Set when `hovered_link` names the provisional link rather than one the
    /// mesh actually contains, so hover and click handling can tell them apart.
    pub(super) hovered_link_is_preview: bool,
    pub(super) selected_link: Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    pub(super) selected_link_eval: Option<Vec<(Position, f64)>>,
    pub(super) preview_link_eval: Option<PreviewLinkEval>,
    pub(super) link_eval_rx: Option<std::sync::mpsc::Receiver<LinkEvaluationMessage>>,
    pub(super) link_eval_tx: std::sync::mpsc::Sender<LinkEvaluationMessage>,
    pub(super) link_eval_pending: std::collections::HashMap<
        (
            LinkPathKind,
            crate::graph::models::NodeId,
            crate::graph::models::NodeId,
        ),
        LinkEvaluationIdentity,
    >,
    pub(super) selected_link_details: Option<SelectedLinkDetails>,
    pub(super) selected_link_details_rx: Option<std::sync::mpsc::Receiver<SelectedLinkDetails>>,
    pub(super) selected_link_details_pending:
        Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
}

pub(super) struct LinkProfile {
    pub(super) job: Option<crate::app::link_profile_jobs::ProfileBuildJob>,
    pub(super) status: String,
    pub(super) snapshot: Option<Arc<crate::link_profile::ProfileSnapshot>>,
    pub(super) generation: u64,
    pub(super) accepted_token: Option<link_profile_jobs::ProfileJobToken>,
    pub(super) ui: crate::app::ui::link_profile::ProfileUiState,
    pub(super) settings: crate::config::LinkProfileSettings,
    pub(super) export_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    pub(super) export_status: String,
    pub(super) identity: Option<LinkEvaluationIdentity>,
    pub(super) failed: bool,
    pub(super) solve_height_identity: Option<LinkEvaluationIdentity>,
    pub(super) height_solve_request: Option<link_profile_jobs::HeightSolveRequest>,
    pub(super) height_proposal: Option<Arc<link_profile_jobs::HeightProposal>>,
    pub(super) height_proposal_rx:
        Option<std::sync::mpsc::Receiver<Result<Arc<link_profile_jobs::HeightProposal>, String>>>,
    pub(super) solve_height_state: solve_height::SolveHeightState,
}

pub(super) struct Ruler {
    /// Ephemeral map ruler points, stored as latitude/longitude pairs.
    pub(super) points: Vec<(f64, f64)>,
    pub(super) anchor_press: Option<ui::map::RulerAnchorPress>,
    pub(super) profile: Option<RulerProfile>,
    pub(super) profile_rx: Option<std::sync::mpsc::Receiver<(u64, Option<RulerProfile>)>>,
    pub(super) profile_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(super) profile_revision: u64,
    pub(super) profile_pending_revision: Option<u64>,
    pub(super) profile_visible: bool,
}

pub(super) struct MapMenu {
    pub(super) target_node: Option<crate::graph::models::NodeId>,
    pub(super) target_link: Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    /// Whether `target_link` was the provisional link, captured at
    /// right-click time so the menu keeps saying so while the pointer moves.
    pub(super) target_link_is_preview: bool,
    pub(super) target_result: Option<SiteFinderResult>,
    pub(super) site_pending: bool,
    pub(super) pointer_pos: Option<egui::Pos2>,
    pub(super) location: Option<Position>,
    pub(super) hovered_coverage: coverage_hover::MenuTarget,
}

pub(super) struct GraphDisplay {
    pub(super) centrality_cache: std::collections::HashMap<crate::graph::models::NodeId, usize>,
    pub(super) site_score_cache: actions::NodeSiteScoreCaches,
    /// The independent-paths map overlay; see `independent_paths`.
    pub(super) independent_paths: independent_paths::IndependentPaths,
    /// View → Independent Paths: draw routes for any two-node selection, not only a
    /// pinned pair.
    pub(super) show_independent_paths: bool,
    pub(super) hop_distance_cache: hop_distance::HopDistanceCache,
    pub(super) graph_color_cache: graph_colors::GraphColorCache,
    pub(super) connectivity_cache: connectivity::ConnectivityCache,
    pub(super) node_rows: node_list::NodeRows,
    pub(super) node_sort_scores: node_sort_scores::NodeSortScores,
    pub(super) circle_cache: range_rings::RangeRingCache,
    pub(super) range_ring_cache: range_rings::RangeRingCache,
}

pub(super) struct GisExport {
    pub(super) show_gis_export_dialog: bool,
    pub(super) geojson_link_dialog: Option<ui::geojson_link::GeoJsonLinkDialog>,
    pub(super) options: crate::app::gis_export::GisExportOptions,
    /// Result channel for the in-flight GIS export. File writing runs on a
    /// worker so a large coverage raster never stalls the UI.
    pub(super) rx:
        Option<std::sync::mpsc::Receiver<Result<crate::app::gis_export::GisExportResult, String>>>,
    pub(super) status: Option<Result<crate::app::gis_export::GisExportResult, String>>,
    pub(super) control: crate::export_job::ExportControl,
}

pub(super) struct VectorLayers {
    pub(super) overlays: Vec<crate::map::vector_layers::VectorOverlay>,
    pub(super) import: vector_import::VectorImportState,
    pub(super) render: vector_render::VectorRenderCache,
}

pub(super) struct RadioSettings {
    pub(super) propagation_settings: crate::engine::propagation::PropagationSettings,
    pub(super) p1812_draft: Option<crate::engine::p1812_complete::P1812Settings>,
    pub(super) p1812_recovery: bool,
    pub(super) show_fade_margin_window: bool,
    pub(super) show_network_frequency_window: bool,
    pub(super) frequency_draft: Option<(u64, f64, f64)>,
    pub(super) show_ambient_noise_window: bool,
}

pub(super) struct History {
    pub(super) undo_stack: Vec<NetworkCommand>,
    pub(super) redo_stack: Vec<NetworkCommand>,
}

pub(super) struct LinkRun {
    pub(super) rx: Option<std::sync::mpsc::Receiver<CalcMessage>>,
    pub(super) cancel: Option<actions::LinkCalculationCancel>,
    pub(super) ambient_noise_results: Arc<
        std::collections::HashMap<
            crate::graph::models::NodeId,
            crate::engine::ambient_noise::NoiseFloorExplanation,
        >,
    >,
    pub(super) site_score_rx: Option<std::sync::mpsc::Receiver<actions::SiteScoreMessage>>,
    /// Which step of the link run is live, for the segmented progress bar.
    pub(super) link_phases: crate::app::calc_phases::PhaseTracker,
    pub(super) is_calculating: bool,
    /// A link run was superseded since the last whole-network run, so the
    /// current links may be missing some its replacement never recomputed.
    /// Such links must not be saved as one solve's output.
    pub(super) links_superseded: bool,
    pub(super) progress: f32,
    pub(super) start_time: Option<Instant>,
    pub(super) status: String,
    /// Preflight storage estimates survive later progress messages. Both are
    /// written by calculation workers and only read briefly by the UI.
    pub(super) link_lidar_storage: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

pub(super) struct CoverageRunState {
    pub(super) adaptive: AdaptiveCoverage,
    /// Bounded so a completed high-resolution run cannot retain its entire
    /// result set while the UI is busy rendering an earlier frame.
    pub(super) tx: std::sync::mpsc::SyncSender<CoverageUpdate>,
    pub(super) rx: std::sync::mpsc::Receiver<CoverageUpdate>,
    pub(super) cancel_flag: std::sync::Arc<AtomicU64>,
    pub(super) pending_coverage_update: Option<CoverageUpdate>,
    pub(super) active_coverage_version: u64,
    pub(super) request_preview: bool,
    pub(super) display_preview: bool,
    pub(super) canceled: bool,
    pub(super) backend: crate::coverage_run::CoverageBackend,
    pub(super) run_algorithm: CoverageAlgorithm,
    pub(super) eta: crate::coverage_eta::CoverageEta,
    pub(super) node_progress: (usize, usize),
    pub(super) start_time: Option<Instant>,
    pub(super) is_calculating_coverage: bool,
    /// Which step of the coverage run is live, for the segmented progress bar.
    pub(super) phases: crate::app::calc_phases::PhaseTracker,
    pub(super) lidar_storage: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub(super) has_received_first_chunk_for_version: bool,
    /// A coverage run held back because the terrain it needs cannot fit in the
    /// tile cache. Resolved by the confirmation dialog.
    pub(super) pending_coverage_request: Option<PendingCoverageRequest>,
    pub(super) pending_coverage_terrain:
        Option<ui::coverage_terrain::PendingCoverageTerrainRequest>,
}

#[derive(Default)]
pub(super) struct AdaptiveCoverage {
    pub(super) expansions: u8,
    pub(super) pass: Option<AdaptiveCoveragePass>,
    pub(super) expanded_ranges: std::collections::HashMap<crate::graph::models::NodeId, f64>,
    pub(super) published_ranges: std::collections::HashMap<crate::graph::models::NodeId, f64>,
}

pub(super) struct AdaptiveCoveragePass {
    pub(super) nodes: Vec<crate::graph::models::ResolvedNodeProfile>,
    pub(super) default_range_m: f64,
    pub(super) targets: Option<std::collections::HashSet<crate::graph::models::NodeId>>,
    pub(super) saturated: std::sync::mpsc::Receiver<crate::graph::models::NodeId>,
}

pub(super) struct CoverageDisplay {
    /// Finished coverage cells. Shared behind an `Arc` so an analysis worker can
    /// take a snapshot of them without a deep copy of every polygon, and without
    /// the million-cell scan it needs running on the UI thread.
    pub(super) cache: std::sync::Arc<Vec<HexCell>>,
    /// Color scale and grid belonging to `cache`, retained while a
    /// replacement run is pending so visual edits cannot restyle old results.
    pub(super) visual_style: Option<coverage_visual::CoverageVisualStyle>,
    pub(super) pending_coverage_visual_style: Option<coverage_visual::CoverageVisualStyle>,
    pub(super) cache_mgr:
        std::sync::Arc<std::sync::Mutex<crate::engine::coverage_cache::CoverageCache>>,
    pub(super) filter_points: Arc<Vec<(f64, f64, f32)>>,
    pub(super) filter_revision: u64,
    pub(super) best_unit_node_colors:
        std::collections::HashMap<crate::graph::models::NodeId, egui::Color32>,
    /// Owner boundary graph of the coverage currently on the map. Empty until a Best Unit run
    /// finishes; kept so palette edits can re-color without recalculating propagation.
    pub(super) best_unit_adjacency: crate::app::actions::BestUnitAdjacency,
    /// User-editable Best Unit palette, seeded from `actions::BEST_UNIT_PALETTE`.
    pub(super) best_unit_palette: Vec<(u8, u8, u8, u8)>,
    pub(super) show_best_unit_palette_window: bool,
    /// The current coverage layer's mesh and any rebuild running for it.
    pub(super) mesh_cache: CoverageMeshSlot,
    pub(super) hover: coverage_hover::HoverCache,
    pub(super) previous_coverage_cache: std::sync::Arc<Vec<HexCell>>,
    pub(super) processed_coverage_cache: Option<std::sync::Arc<Vec<HexCell>>>,
    pub(super) rf_3d_publication: ui::map_3d::coverage::RfCoveragePublication,
    pub(super) visual_rx: Option<std::sync::mpsc::Receiver<actions::CoverageVisualResult>>,
    pub(super) visual_owner_colors: Option<Arc<actions::CoverageOwnerColors>>,
    /// Set to stop the smoothing worker whose result `visual_rx` is waiting for.
    pub(super) visual_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The dimmed previous-run layer's mesh and any rebuild running for it.
    pub(super) previous_coverage_mesh_cache: CoverageMeshSlot,
    /// True when `cache` holds a fully finished coverage rather than
    /// a partial one from a canceled calculation. Only complete coverages are
    /// promoted to the dimmed "stale" layer while the next one computes.
    pub(super) cache_complete: bool,
    pub(super) population: Option<CoveragePopulation>,
    pub(super) population_rx: Option<std::sync::mpsc::Receiver<(u64, usize, CoveragePopulation)>>,
    pub(super) population_data_revision: usize,
    pub(super) free_space_centers: Arc<Vec<(f64, f64)>>,
}

pub(super) struct CoverageSettings {
    pub(super) edit_baseline: Option<(u64, super::CoverageEdit)>,
    pub(super) algorithm: CoverageAlgorithm,
    pub(super) all_sites: bool,
    pub(super) workspace_ready: bool,
    pub(super) test_node: NodeProfile,
    pub(super) mode: CoverageMode,
    pub(super) angular_resolution_deg: f64,
    pub(super) blur_radius: usize,
    pub(super) use_patterns: bool,
    pub(super) min_cluster_size: usize,
    pub(super) merge_mode: CoverageMergeMode,
    pub(super) opacity: f32,
    pub(super) blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) hex_resolution_m: f64,
    pub(super) range_m: f64,
    pub(super) flash_test_node_until: Option<Instant>,
}

pub(super) struct GroupEditing {
    pub(super) show_node_groups_window: bool,
    pub(super) groups_edit_baseline:
        Option<Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>>,
    pub(super) new_group_name_draft: String,
    pub(super) node_group_editor: ui::windows::NodeGroupEditorState,
    pub(super) new_group_color_enabled: bool,
    pub(super) new_group_color_draft: [u8; 4],
    pub(super) node_group_filter: NodeGroupFilter,
    pub(super) node_list_group_by_group: bool,
}

pub(super) struct NetworkImports {
    pub(super) file_import_group_target: crate::graph::models::ImportGroupTarget,
    pub(super) online_import_group_target: crate::graph::models::ImportGroupTarget,
    pub(super) node_import_report: Option<NodeImportReport>,
    pub(super) show_rm_warnings: Option<Vec<String>>,
    pub(super) rm_import_collisions: Option<RmImportConflicts>,
    pub(super) rm_import_no_changes: Option<usize>,
    /// What the last "Import RidgeCast Network" merge did, until the user
    /// dismisses the report.
    pub(super) network_merge_report: Option<NetworkMergeReport>,
    pub(super) migration_warning: Option<String>,
}

pub(super) struct Guides {
    pub(super) site_finder_guide_auto_show: bool,
    pub(super) map_guide: ui::companion_guide::CompanionGuide,
    pub(super) map_guide_auto_show: bool,
    pub(super) node_guide: ui::companion_guide::CompanionGuide,
    pub(super) node_guide_auto_show: bool,
    pub(super) tool_guides: ui::tool_guides::ToolGuides,
    pub(super) tool_guide_auto_show: std::collections::BTreeMap<String, bool>,
}

pub(super) struct SiteScan {
    pub(super) water_snapshot:
        Arc<std::sync::Mutex<Option<crate::map::water_vector::WaterVectorSnapshot>>>,
    pub(super) show_site_finder_window: bool,
    pub(super) site_workbench: ui::site_finder_window::SiteFinderUiState,
    pub(super) suppression_work: site_suppression::Work,
    pub(super) display_suppression: Option<crate::site_export::SiteScoreDisplay>,
    pub(super) scan_coverage: Option<crate::engine::site_finder::ExistingCoverageSource>,
    pub(super) scan_assumptions: Option<Arc<crate::engine::site_assumptions::SiteScanAssumptions>>,
    pub(super) completed_assumptions:
        Option<Arc<crate::engine::site_assumptions::SiteScanAssumptions>>,
    pub(super) results_revision: u64,
    pub(super) top_sites: site_rankings::TopSitesCache,
    pub(super) hover_index: site_hover::HoverCache,
    pub(super) results: Arc<crate::site_results::SiteResults>,
    /// Fine-resolution hexels from recursion/subdivide scans, drawn on top of
    /// the base grid instead of replacing it. Appended coarse-to-fine, so
    /// paint order (base, then this) keeps the finest cells on top.
    pub(super) overlay_results: Arc<crate::site_results::SiteResults>,
    /// Length of `overlay_results` when the current overlay scan
    /// started; the scan's finished update replaces everything past this.
    pub(super) overlay_baseline: usize,
    /// Whether the in-flight scan is an overlay (points-based) scan.
    pub(super) scan_is_overlay: bool,
    /// Cell size of the in-flight scan, meters. Overlay scans run at finer
    /// resolutions than the Evaluation Resolution slider, which they must not
    /// modify.
    pub(super) scan_resolution_m: f64,
    /// Observed Full quality CPU scan rates from this session, keyed by workload settings.
    pub(super) observed_rates: Vec<ui::site_finder_window::SiteFinderObservedThroughput>,
    pub(super) terrain_estimate: Option<(u64, crate::engine::terrain::TerrainRequestEstimate)>,
    pub(super) terrain_estimate_rx: Option<(
        u64,
        std::sync::mpsc::Receiver<(u64, crate::engine::terrain::TerrainRequestEstimate)>,
    )>,
    pub(super) terrain_estimate_generation: Arc<AtomicU64>,
    pub(super) terrain_estimate_version: u64,
    /// Status updates from a running image export, drained into
    /// `status` each frame.
    pub(super) export_rx: Option<std::sync::mpsc::Receiver<String>>,
    pub(super) export_control: crate::export_job::ExportControl,
    pub(super) export_status: Option<String>,
    pub(super) import_epoch: u64,
    pub(super) import_rx: Option<
        std::sync::mpsc::Receiver<
            Result<
                (
                    std::path::PathBuf,
                    crate::app::site_export::SiteFinderExport,
                ),
                String,
            >,
        >,
    >,
    pub(super) highlighted_site: Option<SiteFinderResult>,
    pub(super) progress: f32,
    pub(super) status: String,
    pub(super) population_ui: site_finder_population::PopulationUi,
    pub(super) start_time: Option<Instant>,
    pub(super) resolution_m: f64,
    pub(super) current_recursion: u32,
    pub(super) tx: crate::site_results::LatestSender<SiteFinderUpdate>,
    pub(super) rx: crate::site_results::LatestReceiver<SiteFinderUpdate>,
    pub(super) cancel_flag: std::sync::Arc<AtomicU64>,
    pub(super) version: u64,
    pub(super) show_results_overlay: bool,
}

pub(super) struct SiteSettings {
    pub(super) placement: crate::engine::site_finder::constraints::PlacementSettings,
    pub(super) exclude_fully_water: bool,
    pub(super) radio: crate::engine::site_assumptions::SiteFinderRadioAssumptions,
    /// Draws one labeled, true-scale example cell in the map viewport. A scan
    /// hides it; changing the evaluation resolution makes it visible again.
    pub(super) show_resolution_preview: bool,
    pub(super) recursion: u32,
    /// Skip sample points the current coverage already serves, so scans rank
    /// sites by what they would add. See `site_finder_coverage_cutoff`.
    pub(super) skip_existing_coverage: bool,
    pub(super) existing_coverage_threshold: crate::engine::site_finder::ExistingCoverageThreshold,
    /// Cluster suppression blend, 0..=1: 0 = gap-proportional, 1 =
    /// winner-take-all. Only meaningful when `site_finder_cluster_radius > 0`.
    /// See `apply_cluster_suppression`.
    pub(super) jealousy: f32,
    pub(super) use_land_cover: bool,
    pub(super) objective: crate::engine::site_assumptions::SiteScoringObjective,
    pub(super) target_scoring_mode: crate::engine::site_assumptions::TargetScoringMode,
    pub(super) target_direction: crate::engine::site_assumptions::SiteTargetDirection,
    pub(super) target_min_fade_margin_enabled: bool,
    pub(super) target_min_fade_margin_db: f64,
    pub(super) factor_in_ambient_noise: bool,
    pub(super) water_weight: f32,
    pub(super) coastline_attenuation: bool,
    pub(super) water_coastline_distance_km: f32,
    pub(super) cluster_radius: u32,
    pub(super) sample_mode: crate::engine::site_finder::SiteSampleMode,
}

pub(super) struct SiteDisplay {
    pub(super) opacity: f32,
    pub(super) blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) raster: Option<egui::TextureHandle>,
    pub(super) raster_multiply_pixels: Option<std::sync::Arc<[u8]>>,
    pub(super) raster_size: [u32; 2],
    pub(super) raster_bounds: Option<(f64, f64, f64, f64)>,
    pub(super) vector_cache: Option<crate::app::ui::map::SiteFinderVectorCache>,
    pub(super) vector_work: crate::app::ui::map::SiteFinderVectorWork,
    pub(super) raster_work: crate::app::ui::map::SiteFinderRasterWork,
    pub(super) render_revision: u64,
}

pub(super) struct MapLayers {
    pub(super) show_terrain_settings_window: bool,
    pub(super) show_layers_drawer: bool,
    pub(super) layers_drawer_pinned: bool,
    pub(super) terrain_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) terrain_opacity: f32,
    pub(super) show_srtm_options: bool,
    pub(super) srtm_options: crate::map::srtm::SrtmRenderOptions,
    /// Outline known terrain tiles on the map, colored by cache/download state.
    pub(super) show_terrain_status_overlay: bool,
    pub(super) clutter_height_draft: Option<(u8, f64)>,
    pub(super) clutter_density_draft: Option<(u8, f64)>,
    pub(super) show_land_cover_settings: bool,
    pub(super) show_land_cover_overlay: bool,
    pub(super) land_cover_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) land_cover_opacity: f32,
    pub(super) show_dsm_overlay: bool,
    pub(super) dsm_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(super) dsm_overlay_opacity: f32,
    pub(super) dsm_draw_mode: crate::map::dsm::DsmDrawMode,
}

pub(super) struct Downloads {
    pub(super) snapshot: std::sync::Arc<[crate::engine::download_tracker::ActiveDownload]>,
    pub(super) snapshot_time: Option<std::time::Instant>,
    /// Proactively download terrain tiles within coverage range of every node.
    pub(super) prefetch_coverage_terrain: bool,
    pub(super) show_download_area_confirm: Option<VisibleTerrainAvailability>,
    pub(super) download_area_count_rx:
        Option<std::sync::mpsc::Receiver<VisibleTerrainAvailability>>,
    pub(super) show_land_cover_download_area_confirm: Option<VisibleLandCoverAvailability>,
    pub(super) land_cover_download_area_count_rx:
        Option<std::sync::mpsc::Receiver<VisibleLandCoverAvailability>>,
    /// Throttles how often the frame loop re-checks the prefetch tile set.
    pub(super) last_prefetch_poll: Option<Instant>,
    /// Last observed TerrainManager::terrain_data_version, to detect when new
    /// (usually higher-detail) tiles have finished loading.
    pub(super) last_terrain_data_version: u64,
    /// Set while a terrain-driven UI refresh is pending its debounce window.
    pub(super) terrain_refresh_pending_since: Option<Instant>,
    pub(super) show_downloads_dialog: bool,
    pub(super) point_data_check: ui::windows::PointDataCheck,
    pub(super) selected_download_id: Option<String>,
    pub(super) selected_download_bounds: Option<crate::engine::terrain::RasterBounds>,
}

pub(super) struct AddNodeDialog {
    pub(super) show_add_node_dialog: bool,
    pub(super) lat: String,
    pub(super) lon: String,
}

pub(super) struct BulkAddDialog {
    pub(super) group_target: crate::graph::models::ImportGroupTarget,
    pub(super) show_bulk_add_nodes_dialog: bool,
    pub(super) mode: crate::app::bulk_parse::BulkAddMode,
    pub(super) pattern: String,
    pub(super) regex: String,
    pub(super) regex_options: crate::app::ui::RegexOptions,
    pub(super) text: String,
    /// Search box in the bulk-add tag picker.
    pub(super) tag_filter: String,
    /// Caret position, in characters, of the bulk-add pattern box, so picked
    /// tags land where the user was typing instead of at the end.
    pub(super) caret: Option<usize>,
    /// Caret position, in characters, of the bulk-add raw regex box.
    pub(super) regex_caret: Option<usize>,
    /// Table format and assignments, rebuilt when the sample row or separator changes.
    pub(super) table: crate::app::bulk_parse::columns::TableMapping,
    /// Sample metadata `(first_row, max_col_count, delimiter, detected_header)` `bulk_add_table.columns`
    /// was built from, used to notice that the pasted data changed underneath the mapping.
    pub(super) columns_source: Option<(
        Vec<String>,
        usize,
        crate::app::ui::bulk_tags::Delimiter,
        bool,
    )>,
    pub(super) manager: crate::app::bulk_parse::BulkParseManager,
    pub(super) submit: Option<crate::app::ui::menu_bar::BulkSubmit>,
}

pub(super) struct NodeImport {
    pub(super) node_sources: Vec<NodeSource>,
    pub(super) show_node_sources_window: bool,
    pub(super) source_results: ui::windows::SourceResults,
    pub(super) filter_regions: String,
    pub(super) filter_viewport: bool,
    pub(super) filter_distance: bool,
    pub(super) filter_distance_km: f64,
    pub(super) role_system_repeater: String,
    pub(super) role_system_room: String,
    pub(super) role_system_companion: String,
    pub(super) role_system_sensor: String,
    pub(super) keep_regionless: bool,
    pub(super) importing_nodes: Arc<std::sync::atomic::AtomicBool>,
    pub(super) cancel: Arc<std::sync::atomic::AtomicBool>,
    pub(super) fetched_nodes:
        Arc<std::sync::Mutex<Option<ridgecast_engine::node_sources::NodeSourceImportResult>>>,
    pub(super) fetch_error: Arc<std::sync::Mutex<Option<String>>>,
    pub(super) status_logs: Arc<std::sync::Mutex<Vec<String>>>,
}

pub(super) struct WindowState {
    pub(super) needs_initial_resize: bool,
    pub(super) needs_initial_fit: Option<(f64, f64, f64, f64)>,
    pub(super) last_window_width: f32,
    pub(super) last_window_height: f32,
    pub(super) last_window_maximized: bool,
    pub(super) window_config_dirty_time: Option<std::time::Instant>,
}
