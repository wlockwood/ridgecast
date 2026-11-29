//! The `app` module orchestrates the state, actions, and user interface
//! for the RidgeCast RF application.

pub mod actions;
mod added_node_view;
mod amateur_render;
pub mod amateur_ui;
mod background_cache;
pub(crate) mod bulk_parse;
mod connectivity;
pub mod coverage_export;
mod coverage_hover;
pub mod coverage_legend;
mod coverage_mesh;
mod coverage_report;
pub mod coverage_stats;
mod coverage_visual;
mod coverage_workspace;
mod credential_store;
mod document_save;
mod drag_preview;
mod file_commands;
mod geojson_link;
mod gpu_diagnostics;
mod graph_colors;
pub mod height_study;
mod hop_distance;
mod independent_paths;
mod legacy_network;
mod link_display;
pub(crate) mod link_profile_jobs;
mod local_data;
mod menu_commands;
mod network_document;
mod node_health;
mod node_list;
mod node_sort_scores;
mod node_source_import;
mod online_api;
pub(crate) use online_api::Access as OnlineAccess;
mod online_networks;
pub(crate) mod packet_delivery;
mod project_bundle;
pub(crate) mod range_rings;
mod repeater_path;
mod site_finder_population;
mod site_hover;
mod site_rankings;
mod site_suppression;
mod site_workflows;
mod source_tests;
mod task_readiness;
#[cfg(test)]
mod test_frame;
pub mod ui;
pub(crate) mod units;
mod updates;
mod vector_import;
mod vector_render;
mod web_map_export;

// The planning code these once wrapped now lives at the crate root, headless.
// Re-exported under their historical `app::` paths so the UI keeps reading the
// way it always did.
pub use crate::config::{InterfaceLevel, InterfaceMode, InterfacePreferences, UiSurface};
pub use crate::{calc_phases, config, coverage_preview, gis_export, node_work, solve_height};
pub use crate::{
    jobs::{
        BestUnitCoverage, CalcMessage, CoverageAlgorithm, CoverageMergeMode, CoverageMode,
        CoverageNodeMargin, CoverageNodeSummary, CoverageUpdate, HexCell, SiteFinderPhase,
        SiteFinderResult, SiteFinderUpdate,
    },
    offline_area, site_export,
};

use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use coverage_mesh::CoverageMeshSlot;
use walkers::Position;

use crate::app::amateur_ui::AmateurUiState;
use crate::engine::parallel::LinkEvaluation;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{DirectedLink, NodeProfile};
use crate::graph::routing::MeshNetwork;
use crate::map::tiles::MapManager;

fn default_map_center() -> Position {
    Position::new(-122.3321, 47.6062) // Downtown Seattle.
}

/// Bridges a background run's [`Wake`](crate::jobs::Wake) to an egui repaint.
///
/// Every worker the UI starts needs this and nothing else from egui, which is
/// what keeps the engine free of a UI dependency.
pub(crate) fn repaint_wake(ctx: &egui::Context) -> crate::jobs::Wake {
    let ctx = ctx.clone();
    crate::jobs::Wake::new(move || ctx.request_repaint())
}

/// Represents a command that mutates the network state, used for undo/redo functionality.
#[derive(Clone)]
// Commands are kept inline because the history is deliberately shallow and
// boxing every node snapshot would complicate the mutation paths without a
// meaningful reduction in retained application memory.
#[allow(clippy::large_enum_variant, dead_code)]
pub enum NetworkCommand {
    /// Coupled authored edits (for example removing a selected node).
    Compound(Vec<NetworkCommand>),
    NodeAdded(NodeProfile),
    MultipleNodesAdded(Vec<NodeProfile>),
    NodeRemoved {
        node: NodeProfile,
        links: Vec<DirectedLink>,
    },
    NodeEdited {
        before: NodeProfile,
        after: NodeProfile,
    },
    NodeMoved {
        id: crate::graph::models::NodeId,
        before_lat: f64,
        before_lon: f64,
        after_lat: f64,
        after_lon: f64,
    },
    MultipleNodesRemoved(Vec<(NodeProfile, Vec<DirectedLink>)>),
    /// A single bulk edit applied to many nodes at once, as `(before, after)`
    /// pairs. One entry so undo/redo treats the whole batch atomically.
    MultipleNodesEdited(Vec<(NodeProfile, NodeProfile)>),
    /// Nodes written into the mesh by one import. Each entry pairs the profile
    /// the import overwrote -- `None` when it created the node -- with the
    /// profile it wrote, so an undo can both remove and restore.
    MultipleNodesImported(Vec<(Option<NodeProfile>, NodeProfile)>),
    /// The system table before and after one change to it. Adding, duplicating,
    /// deleting and editing a system all land here, because every one of them
    /// is fully described by the table on either side of the change.
    SystemsChanged {
        before: Arc<std::collections::HashMap<String, crate::graph::models::SystemProfile>>,
        after: Arc<std::collections::HashMap<String, crate::graph::models::SystemProfile>>,
    },
    /// The node group catalog before and after an edit.
    GroupsChanged {
        before: Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>,
        after: Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>,
    },
    /// Network-wide settings: the operating frequency and the colouring and
    /// Best Unit thresholds stored alongside it in the network file.
    SettingsChanged {
        before: NetworkSettings,
        after: NetworkSettings,
    },
    CoverageWorkspaceChanged {
        before: crate::coverage_workspace::CoverageWorkspace,
        after: crate::coverage_workspace::CoverageWorkspace,
    },
    /// The per-site coverage ranges before they were reset to the workspace default.
    NodeCoverageRangesReset(Vec<(crate::graph::models::NodeId, f64)>),
    VectorLayersChanged {
        before: Vec<crate::vector_layers::VectorOverlay>,
        after: Vec<crate::vector_layers::VectorOverlay>,
    },
    /// A whole-network replacement, used by imports that merge into the network
    /// already open rather than adding to it node by node.
    NetworkReplaced {
        before: Arc<crate::graph::routing::MeshNetwork>,
        after: Arc<crate::graph::routing::MeshNetwork>,
    },
}

/// The network-wide settings an undo entry has to restore together: they live
/// in two different places on [`MeshNetwork`] but the user edits them as one
/// set of network properties.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct NetworkSettings {
    pub frequency_mhz: f64,
    pub config: crate::graph::routing::NetworkConfig,
}

#[allow(dead_code)]
impl NetworkSettings {
    /// Reads the current settings off `mesh`.
    pub fn capture(mesh: &MeshNetwork) -> Self {
        Self {
            frequency_mhz: mesh.frequency_mhz,
            config: mesh.config.clone(),
        }
    }

    /// Writes these settings back onto `mesh`.
    pub fn restore(&self, mesh: &mut MeshNetwork) {
        mesh.frequency_mhz = self.frequency_mhz;
        mesh.config = self.config.clone();
    }
}

/// One independently saved settings file; the key for [`SettingsSaveState`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum SettingsSaveKind {
    Units,
    InterfacePreferences,
    Map,
    SiteFinder,
    LinkProfile,
    Terrain,
    PopulationSources,
    CacheBudgets,
    CacheDirectory,
    Propagation,
    BestUnitPalette,
    NodeSources,
    WindowConfig,
    RecentNetworks,
    LocalSources,
}

impl SettingsSaveKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Units => "Display units",
            Self::InterfacePreferences => "Interface preferences",
            Self::Map => "Map settings",
            Self::SiteFinder => "Site Finder settings",
            Self::LinkProfile => "Link Profile settings",
            Self::Terrain => "Terrain settings",
            Self::PopulationSources => "Population sources",
            Self::CacheBudgets => "Geodata cache budgets",
            Self::CacheDirectory => "Cache directory",
            Self::Propagation => "Propagation settings",
            Self::BestUnitPalette => "Best Unit palette",
            Self::NodeSources => "Node sources",
            Self::WindowConfig => "Window configuration",
            Self::RecentNetworks => "Recent networks",
            Self::LocalSources => "Local categorical sources",
        }
    }
}

/// Tracks background settings saves per [`SettingsSaveKind`]. Each save gets a
/// generation number so a slow, older save finishing late cannot clear the
/// pending flag or overwrite the error of a newer one.
#[derive(Default)]
pub(crate) struct SettingsSaveState {
    pub(crate) generations: std::collections::BTreeMap<SettingsSaveKind, u64>,
    pub(crate) pending: std::collections::BTreeSet<SettingsSaveKind>,
    pub(crate) errors: std::collections::BTreeMap<SettingsSaveKind, String>,
}

impl SettingsSaveState {
    /// Marks a save of `kind` as pending, clears its last error, and returns
    /// the generation the worker must hand back to [`Self::finish`].
    pub(crate) fn begin(&mut self, kind: SettingsSaveKind) -> u64 {
        let generation = self.generations.entry(kind).or_default();
        *generation = generation.wrapping_add(1);
        self.pending.insert(kind);
        self.errors.remove(&kind);
        *generation
    }

    /// Records a save result. Returns `false` and changes nothing when
    /// `generation` is stale (a newer save of the same kind has begun).
    pub(crate) fn finish(
        &mut self,
        kind: SettingsSaveKind,
        generation: u64,
        result: Result<(), String>,
    ) -> bool {
        if self.generations.get(&kind) != Some(&generation) {
            return false;
        }
        self.pending.remove(&kind);
        match result {
            Ok(()) => {
                self.errors.remove(&kind);
            }
            Err(error) => {
                self.errors.insert(kind, error);
            }
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct CacheBudgetState {
    pub(crate) loading: bool,
    pub(crate) warning: Option<String>,
    pub(crate) show_warning: bool,
    pub(crate) repair_budgets: Option<crate::engine::disk_cache::CacheBudgets>,
    pub(crate) pending_budgets: Option<crate::engine::disk_cache::CacheBudgets>,
}

impl CacheBudgetState {
    /// Applies the startup cache-budget load. A warning (unreadable file) keeps
    /// the activated budgets as a repair draft the user can save over it.
    pub(crate) fn loaded(
        &mut self,
        activation: crate::app::config::CacheBudgetActivation,
    ) -> crate::engine::disk_cache::CacheBudgets {
        self.loading = false;
        self.warning = activation.warning;
        self.show_warning = self.warning.is_some();
        self.repair_budgets = self.warning.as_ref().map(|_| activation.budgets);
        activation.budgets
    }

    /// Completes a budget save. Returns the budgets to enforce only when this
    /// save was current, succeeded, and repaired an outstanding warning;
    /// otherwise `None`.
    pub(crate) fn finish_save(
        &mut self,
        saves: &mut SettingsSaveState,
        generation: u64,
        result: Result<(), String>,
    ) -> Option<crate::engine::disk_cache::CacheBudgets> {
        let successful = result.is_ok();
        if !saves.finish(SettingsSaveKind::CacheBudgets, generation, result) || !successful {
            return None;
        }
        let saved = self.pending_budgets.take();
        if self.warning.take().is_some() {
            self.show_warning = false;
            self.repair_budgets = None;
            saved
        } else {
            None
        }
    }
}

#[cfg(test)]
mod cache_budget_state_tests {
    use super::{CacheBudgetState, SettingsSaveKind, SettingsSaveState};
    use crate::engine::disk_cache::CacheBudgets;

    #[test]
    fn cache_budgets_load_failure_opens_warning_and_retains_repair_draft() {
        let mut state = CacheBudgetState {
            loading: true,
            ..Default::default()
        };
        let budgets = state.loaded(crate::app::config::CacheBudgetActivation {
            budgets: CacheBudgets::default(),
            warning: Some("Cannot read cache_budget_config.json".to_owned()),
        });

        assert!(!state.loading);
        assert!(!budgets.any_limit());
        assert!(state.warning.is_some());
        assert!(state.show_warning);
        assert_eq!(state.repair_budgets, Some(CacheBudgets::default()));
    }

    #[test]
    fn cache_budgets_repair_enforces_only_the_latest_successful_save() {
        let repaired = CacheBudgets {
            terrain_limit_mb: Some(4096),
            ..Default::default()
        };
        let mut state = CacheBudgetState {
            warning: Some("Budget file is unreadable".to_owned()),
            show_warning: true,
            repair_budgets: Some(repaired),
            pending_budgets: Some(repaired),
            ..Default::default()
        };
        let mut saves = SettingsSaveState::default();
        let old = saves.begin(SettingsSaveKind::CacheBudgets);
        assert_eq!(
            state.finish_save(&mut saves, old, Err("Disk is full".to_owned())),
            None
        );
        assert!(state.warning.is_some());
        assert!(saves.errors.contains_key(&SettingsSaveKind::CacheBudgets));
        let retry = saves.begin(SettingsSaveKind::CacheBudgets);
        assert_eq!(state.finish_save(&mut saves, old, Ok(())), None);
        assert!(state.warning.is_some());

        assert_eq!(state.finish_save(&mut saves, retry, Ok(())), Some(repaired));
        assert!(state.warning.is_none());
        assert!(!state.show_warning);
        assert!(state.repair_budgets.is_none());
        assert!(saves.errors.is_empty());
    }
}

#[cfg(test)]
mod settings_save_tests {
    use super::{SettingsSaveKind, SettingsSaveState};

    #[test]
    fn stale_failure_does_not_replace_newer_success() {
        let mut state = SettingsSaveState::default();
        let old = state.begin(SettingsSaveKind::Map);
        let latest = state.begin(SettingsSaveKind::Map);

        assert!(state.finish(SettingsSaveKind::Map, latest, Ok(())));
        assert!(!state.finish(SettingsSaveKind::Map, old, Err("old disk error".to_owned()),));
        assert!(state.errors.is_empty());
        assert!(state.pending.is_empty());
    }

    #[test]
    fn failed_save_can_be_retried_without_losing_other_errors() {
        let mut state = SettingsSaveState::default();
        let map = state.begin(SettingsSaveKind::Map);
        let terrain = state.begin(SettingsSaveKind::Terrain);
        assert!(state.finish(SettingsSaveKind::Map, map, Err("map error".to_owned())));
        assert!(state.finish(
            SettingsSaveKind::Terrain,
            terrain,
            Err("terrain error".to_owned())
        ));

        let retry = state.begin(SettingsSaveKind::Map);
        assert!(!state.errors.contains_key(&SettingsSaveKind::Map));
        assert!(state.errors.contains_key(&SettingsSaveKind::Terrain));
        assert!(state.finish(SettingsSaveKind::Map, retry, Ok(())));
        assert!(!state.errors.contains_key(&SettingsSaveKind::Map));
        assert!(state.errors.contains_key(&SettingsSaveKind::Terrain));
    }
}

pub(crate) struct PreparedCacheLayout {
    pub(crate) layout: crate::app::config::CacheLayout,
    pub(crate) target: String,
    pub(crate) source_revisions: (u64, u64),
    pub(crate) terrain_manager: Arc<crate::engine::terrain::TerrainManager>,
    pub(crate) land_cover_manager: Arc<crate::engine::landcover::LandCoverManager>,
    pub(crate) population_manager: Arc<crate::engine::population::PopulationManager>,
}

pub(crate) enum IoMessage {
    StartupNetworkLoadFinished(network_document::NetworkLoadRequest),
    CoverageBudgetExceeded(u64, PendingCoverageRequest),
    CoverageTerrainMissing(u64, ui::coverage_terrain::PendingCoverageTerrainRequest),
    /// A network file was read and parsed on an I/O worker. The UI thread owns
    /// replacing the active mesh when this arrives.
    NetworkLoaded(Box<LoadedNetwork>),
    NetworkLoadFailed(network_document::NetworkLoadRequest, String),
    CacheBudgetsLoaded(crate::app::config::CacheBudgetActivation),
    SettingsSaveFinished(SettingsSaveKind, u64, Result<(), String>),
    CacheDirectoryPrepared(u64, Result<PreparedCacheLayout, String>),
    NodesImported(
        std::time::Duration,
        Vec<crate::graph::models::NodeProfile>,
        u64,
        FileImportGroups,
    ),
    /// A Radio Mobile unit import completed against a worker-owned network snapshot.
    RadioMobileImported(
        std::time::Duration,
        crate::graph::routing::MeshNetwork,
        crate::graph::rm_import::RmImportResult,
        u64,
        u64,
        FileImportGroups,
    ),
    /// Another RidgeCast network file was merged into a worker-owned snapshot
    /// of the open network. The UI thread swaps the merged network in.
    NetworkMerged(
        std::time::Duration,
        std::path::PathBuf,
        crate::graph::routing::MeshNetwork,
        crate::graph::network_merge::NetworkMergeResult,
        u64,
        u64,
    ),
    LinksExported(std::path::PathBuf),
    ImportError(String),
}

/// The outcome of merging another network file into the open one, paired with
/// the file it came from so the report can name it.
pub(crate) struct NetworkMergeReport {
    pub(crate) path: std::path::PathBuf,
    pub(crate) result: crate::graph::network_merge::NetworkMergeResult,
    pub(crate) default_group_suggestion: String,
    pub(crate) group_target: crate::graph::models::ImportGroupTarget,
}

/// Active group filter applied to the left Network panel site list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NodeGroupFilter {
    #[default]
    All,
    Ungrouped,
    Group(String),
}

/// Post-import summary dialog allowing imported nodes from file imports
/// (Radio Mobile CSV, Legacy Site List) to be placed into node groups.
#[derive(Debug, Clone)]
pub(crate) struct NodeImportReport {
    pub(crate) title: String,
    pub(crate) summary: String,
    pub(crate) default_group_suggestion: String,
    pub(crate) node_ids: Vec<crate::graph::models::NodeId>,
    pub(crate) group_target: crate::graph::models::ImportGroupTarget,
}

pub(crate) struct RmImportCollision {
    pub(crate) ours: crate::graph::models::NodeProfile,
    pub(crate) theirs: crate::graph::models::NodeProfile,
    pub(crate) use_theirs: bool,
}

/// Group choices and naming suggestion captured for a particular file import.
pub(crate) struct FileImportGroups {
    pub(crate) target: crate::graph::models::ImportGroupTarget,
    pub(crate) suggested_name: String,
}

pub(crate) struct RmImportConflicts {
    pub(crate) collisions: Vec<RmImportCollision>,
    pub(crate) group_target: crate::graph::models::ImportGroupTarget,
}

/// View modes for the map overlay.
#[derive(PartialEq, Clone)]
pub enum ViewMode {
    /// Standard view showing all nodes and viable links.
    Global,
    /// Vulnerability view highlighting vulnerable nodes based on connection quality and quantity.
    Vulnerability,
}

/// Population reached by the last completed coverage run, split into the signal
/// bands the map already colors by.
///
/// The bands are exclusive — a cell counts once, in the best band it qualifies
/// for — so `good + fair + marginal` is the population with at least marginal
/// service, not triple-counted.
#[derive(Clone, Copy, Default)]
pub(crate) struct CoveragePopulation {
    pub(crate) good: f64,
    pub(crate) fair: f64,
    pub(crate) marginal: f64,
    pub(crate) poor: f64,
    /// Everyone the run's cells cover, including cells too weak to fall in any
    /// named band. Superset of the three bands above.
    pub(crate) total: f64,
    /// People inside the footprint the same nodes would reach on free-space path
    /// loss alone — no terrain, no clutter — capped at each node's configured
    /// coverage range. The denominator the bands are reported against, so a
    /// percentage reads as "of everyone this site could theoretically serve".
    pub(crate) free_space: f64,
    pub(crate) band_sampled: [usize; 4],
    pub(crate) band_missing: [usize; 4],
    pub(crate) free_space_sampled: usize,
    pub(crate) free_space_missing: usize,
}

impl CoveragePopulation {
    /// Share of the free-space footprint's population a band accounts for.
    /// `None` when the footprint is empty or holds no people, where a
    /// percentage would be a division by zero rather than a real zero.
    pub(crate) fn share_of_free_space(&self, band: f64) -> Option<f64> {
        (self.free_space > 0.0 && self.free_space_missing == 0 && self.band_missing == [0; 4])
            .then(|| band / self.free_space * 100.0)
    }
}

/// The node being dragged on the map.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DraggingNodeState {
    pub(crate) id: crate::graph::models::NodeId,
    /// Latitude the node had when the drag began, kept for undo.
    pub(crate) start_lat: f64,
    /// Longitude the node had when the drag began, kept for undo.
    pub(crate) start_lon: f64,
    /// Last hex cell the node was seen in; `None` until the pointer first lands on one. Drives
    /// the provisional link preview, which refreshes on every new cell.
    pub(crate) last_hex: Option<(i32, i32)>,
    /// Decides when the real-time coverage preview restarts.
    pub(crate) preview: drag_preview::DragPreview,
}

/// A network file read and parsed on an I/O worker.
pub(crate) struct LoadedNetwork {
    /// How long the worker took to read and parse the file.
    pub(crate) duration: std::time::Duration,
    /// Absolute path of the file.
    pub(crate) path: std::path::PathBuf,
    pub(crate) mesh: crate::graph::routing::MeshNetwork,
    /// Saved-document baseline for dirty tracking.
    pub(crate) baseline: std::sync::Arc<crate::graph::routing::MeshState>,
    /// Whether to add the path to recent networks.
    pub(crate) remember: bool,
    /// Whether the file was migrated from an older format.
    pub(crate) migrated: bool,
    /// Request token that detects superseded loads.
    pub(crate) request: network_document::NetworkLoadRequest,
}

/// Fade margin sampled along the provisional path between two selected nodes
/// that have no computed link between them.
///
/// The samples cost a full propagation sweep, so they are cached until the pair or
/// either endpoint changes rather than being recomputed every frame.
pub(crate) struct PreviewLinkEval {
    pub(crate) source_id: crate::graph::models::NodeId,
    pub(crate) target_id: crate::graph::models::NodeId,
    /// `(lat, lon)` of each endpoint when the samples were taken.
    pub(crate) endpoints: [(f64, f64); 2],
    pub(crate) points: Vec<(Position, f64)>,
}

impl PreviewLinkEval {
    /// Whether these samples still describe the given pair at its current
    /// position.
    pub(crate) fn matches(
        &self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        endpoints: [(f64, f64); 2],
    ) -> bool {
        self.source_id == source_id && self.target_id == target_id && self.endpoints == endpoints
    }

    /// End-to-end fade margin, i.e. the value at the receiving end.
    pub(crate) fn fade_margin_db(&self) -> Option<f64> {
        self.points.last().map(|(_, snr)| *snr)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LinkPathKind {
    Preview,
    SelectedOverlay,
}

/// Everything a background link evaluation read, kept so a reply is applied
/// only if the live inputs still compare equal to the ones it was computed from.
#[derive(Clone, PartialEq)]
pub(crate) struct LinkEvaluationIdentity {
    pub(crate) document_epoch: u64,
    pub(crate) authored_revision: u64,
    pub(crate) propagation: crate::engine::propagation::PropagationSettings,
    pub(crate) land_cover: crate::engine::landcover::LandCoverConfig,
    pub(crate) ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    pub(crate) frequency_mhz: f64,
    pub(crate) source: crate::graph::models::ResolvedNodeProfile,
    pub(crate) target: crate::graph::models::ResolvedNodeProfile,
}

impl LinkEvaluationIdentity {
    /// Whether a worker may be started for this snapshot. `false` for NaN or
    /// non-finite radio values and a non-positive frequency, so imported bad data
    /// neither panics a worker nor loops rescheduling it.
    fn has_schedulable_inputs(&self) -> bool {
        // YAML can contain NaN in radios or nested settings. Such a snapshot
        // never compares equal to its pending reply and would reschedule on
        // every UI frame. Require a reflexive identity before starting work.
        if !PartialEq::eq(self, self)
            || !self.frequency_mhz.is_finite()
            || self.frequency_mhz <= 0.0
        {
            return false;
        }
        [&self.source, &self.target].iter().all(|radio| {
            [
                radio.lat,
                radio.lon,
                radio.tx_power_dbm,
                radio.rx_sensitivity_dbm,
                radio.receiver_noise_figure_db,
                radio.noise_equivalent_bandwidth_hz,
                radio.antenna_gain_dbi,
                radio.antenna_height_agl,
                radio.system_loss_db,
                radio.antenna_azimuth_deg,
                radio.antenna_front_to_back_db,
                radio.antenna_elevation_deg,
                radio.coverage_resolution_m,
                radio.coverage_angular_resolution_deg,
            ]
            .into_iter()
            .all(f64::is_finite)
                && radio.coverage_range_m.is_none_or(f64::is_finite)
        })
    }
}

#[cfg(test)]
mod link_identity_tests {
    use super::LinkEvaluationIdentity;

    fn identity() -> LinkEvaluationIdentity {
        let radio = crate::graph::models::NodeProfile::default().resolve(None);
        LinkEvaluationIdentity {
            document_epoch: 0,
            authored_revision: 0,
            propagation: Default::default(),
            land_cover: Default::default(),
            ambient_noise: Default::default(),
            frequency_mhz: 915.0,
            source: radio.clone(),
            target: radio,
        }
    }

    #[test]
    fn imported_nonfinite_radio_cannot_schedule_a_link_worker() {
        let mut snapshot = identity();
        assert!(snapshot.has_schedulable_inputs());
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let authored = crate::graph::models::NodeProfile {
                tx_power_dbm: Some(value),
                ..Default::default()
            };
            let yaml = serde_yaml::to_string(&authored).unwrap();
            let imported: crate::graph::models::NodeProfile = serde_yaml::from_str(&yaml).unwrap();
            snapshot.source = imported.resolve(None);
            assert!(!snapshot.has_schedulable_inputs());
        }
    }

    #[test]
    fn nonreflexive_settings_and_nonfinite_frequency_cannot_schedule() {
        let mut snapshot = identity();
        snapshot.ambient_noise.local_blend = f64::NAN;
        assert!(!snapshot.has_schedulable_inputs());
        snapshot = identity();
        for frequency in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0] {
            snapshot.frequency_mhz = frequency;
            assert!(!snapshot.has_schedulable_inputs());
        }
    }
}

pub(crate) enum LinkEvaluationMessage {
    Path {
        kind: LinkPathKind,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        endpoints: [(f64, f64); 2],
        points: Vec<(Position, f64)>,
        identity: LinkEvaluationIdentity,
    },
}

#[derive(Clone)]
pub(crate) struct RulerProfile {
    pub(crate) samples: Vec<(f64, Option<f64>)>,
    pub(crate) total_distance_m: f64,
}

/// Formats a ruler distance in metres in the user's display units.
pub(crate) fn format_ruler_distance(distance_m: f64, units: units::UnitSystem) -> String {
    units.distance(distance_m)
}

pub(crate) struct SelectedLinkDetails {
    pub(crate) geometric_ray_elevation_deg: f64,
    pub(crate) propagation: crate::engine::propagation::PropagationSettings,
    pub(crate) document_epoch: u64,
    pub(crate) authored_revision: u64,
    pub(crate) source_id: crate::graph::models::NodeId,
    pub(crate) target_id: crate::graph::models::NodeId,
    pub(crate) terrain_source_summary: String,
    pub(crate) land_cover_loss_db: f64,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum LinkSortMode {
    Snr,
    Distance,
    Alphabetical,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum NodeSortMode {
    Alphabetical,
    GoodLinks,
    HarmonicConnectivity,
    Elevation,
    /// Site Finder score weighted by covered land area.
    SiteScoreArea,
    /// Site Finder score weighted by covered population.
    SiteScorePopulation,
}

impl NodeSortMode {
    /// `Some(grade_by_population)` for the Site Finder score sorts.
    pub(crate) fn site_score_population(self) -> Option<bool> {
        match self {
            Self::SiteScoreArea => Some(false),
            Self::SiteScorePopulation => Some(true),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum NodeIconView {
    ConnectivityHealth,
    HarmonicConnectivity,
    SiteFinderNetwork,
    SiteFinderVisible,
    SiteFinderPopulation,
    HopDistance,
}

impl NodeIconView {
    pub fn is_site_finder(self) -> bool {
        matches!(
            self,
            NodeIconView::SiteFinderNetwork
                | NodeIconView::SiteFinderVisible
                | NodeIconView::SiteFinderPopulation
        )
    }

    pub fn is_population(self) -> bool {
        matches!(self, NodeIconView::SiteFinderPopulation)
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum NodeNameView {
    FullNames,
    ShortNames,
    IconOnly,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum LinkViewMode {
    FadeMargin,
    Distance,
    Fortuity,
    ConnectivityPotential,
    Hidden,
}

impl LinkViewMode {
    pub(crate) fn for_viewport(self, advanced: bool) -> Self {
        match self {
            Self::Fortuity | Self::ConnectivityPotential if !advanced => Self::FadeMargin,
            other => other,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub enum NodeSourceType {
    LetsMeshApi,
    CoreScopeApi,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NodeSource {
    pub name: String,
    pub url: String,
    pub source_type: NodeSourceType,
    pub enabled: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub struct WindowConfig {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// Opacity multiplier applied to retained ("stale") coverage while the next
/// coverage is being computed, so it reads as outdated rather than current.
pub(crate) const STALE_COVERAGE_DIM: f32 = 0.8;

/// A coverage run paused at the cache-size confirmation. Holds everything
/// needed to start it unchanged, so the user's choice is the only variable.
pub struct PendingCoverageRequest {
    pub nodes: Vec<crate::graph::models::ResolvedNodeProfile>,
    pub estimate: crate::engine::terrain::CoverageCacheEstimate,
}

pub struct RidgeCastApp {
    // === Core Mapping and Network Data ===
    pub(crate) map_manager: MapManager,
    pub(crate) terrain_manager: Arc<TerrainManager>,
    pub(crate) mesh: MeshNetwork,
    pub(crate) current_network_path: Option<std::path::PathBuf>,
    pub(crate) last_window_title: String,
    pub(crate) network_document: network_document::NetworkDocumentState,
    pub(crate) document_save: document_save::DocumentSaveState,
    pub(crate) online_networks: online_networks::OnlineNetworks,
    pub(crate) menu_files: file_commands::FileCommandState,
    pub(crate) node_health: node_health::NodeHealthState,
    pub(crate) prewarm_gate: connectivity::PrewarmGate,
    pub(crate) network_close_rx:
        Option<std::sync::mpsc::Receiver<network_document::NetworkCloseReply>>,
    pub(crate) amateur: AmateurUiState,

    // === UI State and Selections ===
    pub(crate) selected_nodes: std::collections::HashSet<crate::graph::models::NodeId>,
    pub(crate) prev_selected_nodes: std::collections::HashSet<crate::graph::models::NodeId>,
    /// Current selected nodes ordered from earliest to most recently selected.
    pub(crate) selected_node_recency: Vec<crate::graph::models::NodeId>,
    pub(crate) prev_selected_hams: std::collections::HashSet<i64>,
    pub(crate) evaluate_link: Option<(
        crate::graph::models::NodeId,
        crate::graph::models::NodeId,
        Option<Arc<LinkEvaluation>>,
    )>,
    /// (original id, editor working copy, last state synced with the mesh).
    /// The third element lets the edit window distinguish its own edits from
    /// external changes to the node (drag, reset buttons, undo) so it can
    /// adopt them instead of clobbering the mesh with a stale copy.
    pub(crate) editing_node: Option<(crate::graph::models::NodeId, NodeProfile, NodeProfile)>,
    /// The node's profile as the single-node editor found it, kept outside
    /// `editing_node` because the map can close or retarget that editor after
    /// the window has already drawn for the frame. Everything one editing
    /// session writes through then still commits as a single undo entry.
    pub(crate) node_edit_baseline: Option<(crate::graph::models::NodeId, NodeProfile)>,
    pub(crate) node_attribute_edit:
        Option<crate::app::ui::windows::node_attributes::NodeAttributeEdit>,
    /// The system table as the Systems Manager found it. That window writes
    /// straight through to the mesh, so this is what a run of edits in it is
    /// measured against when the interaction settles.
    pub(crate) systems_edit_baseline:
        Option<Arc<std::collections::HashMap<String, crate::graph::models::SystemProfile>>>,
    /// Working state of the bulk (multi-node) editor, if it is open. Unlike the
    /// single-node editor this never writes through live: the batch is applied
    /// as one undoable command when the user confirms it.
    pub(crate) bulk_editing_nodes: Option<crate::app::ui::windows::BulkNodeEdit>,
    pub(crate) hovered_link: Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    /// Set when `hovered_link` names the provisional link rather than one the
    /// mesh actually contains, so hover and click handling can tell them apart.
    pub(crate) hovered_link_is_preview: bool,
    pub(crate) selected_link: Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    pub(crate) selected_link_eval: Option<Vec<(Position, f64)>>,
    pub(crate) link_profile_job: Option<crate::app::link_profile_jobs::ProfileBuildJob>,
    pub(crate) link_profile_status: String,
    pub(crate) link_profile_snapshot: Option<Arc<crate::link_profile::ProfileSnapshot>>,
    pub(crate) link_profile_generation: u64,
    pub(crate) link_profile_accepted_token: Option<link_profile_jobs::ProfileJobToken>,
    pub(crate) link_profile_ui: crate::app::ui::link_profile::ProfileUiState,
    pub(crate) link_profile_settings: crate::config::LinkProfileSettings,
    pub(crate) link_profile_export_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    pub(crate) link_profile_export_status: String,
    pub(crate) preview_link_eval: Option<PreviewLinkEval>,
    pub(crate) link_eval_rx: Option<std::sync::mpsc::Receiver<LinkEvaluationMessage>>,
    pub(crate) link_eval_tx: std::sync::mpsc::Sender<LinkEvaluationMessage>,
    pub(crate) link_profile_identity: Option<LinkEvaluationIdentity>,
    pub(crate) link_profile_failed: bool,
    pub(crate) solve_height_identity: Option<LinkEvaluationIdentity>,
    pub(crate) height_solve_request: Option<link_profile_jobs::HeightSolveRequest>,
    pub(crate) height_proposal: Option<Arc<link_profile_jobs::HeightProposal>>,
    pub(crate) height_proposal_rx:
        Option<std::sync::mpsc::Receiver<Result<Arc<link_profile_jobs::HeightProposal>, String>>>,
    pub(crate) link_eval_pending: std::collections::HashMap<
        (
            LinkPathKind,
            crate::graph::models::NodeId,
            crate::graph::models::NodeId,
        ),
        LinkEvaluationIdentity,
    >,
    /// Ephemeral map ruler points, stored as latitude/longitude pairs.
    pub(crate) ruler_points: Vec<(f64, f64)>,
    pub(crate) map_terrain_queries: crate::app::ui::map::MapTerrainQueries,
    pub(crate) fit_coverage_job: Option<crate::app::coverage_workspace::FitCoverageJob>,
    pub(crate) ruler_anchor_press: Option<ui::map::RulerAnchorPress>,
    pub(crate) ruler_profile: Option<RulerProfile>,
    pub(crate) ruler_profile_rx: Option<std::sync::mpsc::Receiver<(u64, Option<RulerProfile>)>>,
    pub(crate) ruler_profile_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) ruler_profile_revision: u64,
    pub(crate) ruler_profile_pending_revision: Option<u64>,
    pub(crate) ruler_profile_visible: bool,
    pub(crate) solve_height_state: solve_height::SolveHeightState,
    pub(crate) selected_link_details: Option<SelectedLinkDetails>,
    pub(crate) updates: updates::UpdaterUi,
    pub(crate) selected_link_details_rx: Option<std::sync::mpsc::Receiver<SelectedLinkDetails>>,
    pub(crate) selected_link_details_pending:
        Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    pub(crate) view_mode: ViewMode,
    pub(crate) node_icon_view: NodeIconView,
    /// The map-only node whose viable neighbors are currently isolated.
    pub(crate) neighbor_filter: Option<crate::graph::models::NodeId>,

    // --- Context Menu Snapshotting ---
    pub(crate) context_menu_target_node: Option<crate::graph::models::NodeId>,
    pub(crate) context_menu_target_link:
        Option<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    /// Whether `context_menu_target_link` was the provisional link, captured at
    /// right-click time so the menu keeps saying so while the pointer moves.
    pub(crate) context_menu_target_link_is_preview: bool,
    pub(crate) context_menu_target_result: Option<SiteFinderResult>,
    pub(crate) context_menu_site_pending: bool,
    pub(crate) context_menu_pointer_pos: Option<egui::Pos2>,
    pub(crate) context_menu_location: Option<Position>,
    pub(crate) context_menu_hovered_coverage: coverage_hover::MenuTarget,
    // ---------------------------------
    pub(crate) centrality_cache: std::collections::HashMap<crate::graph::models::NodeId, usize>,
    pub(crate) site_score_cache: actions::NodeSiteScoreCaches,
    /// The independent-paths map overlay; see `independent_paths`.
    pub(crate) independent_paths: independent_paths::IndependentPaths,
    /// View → Independent Paths: draw routes for any two-node selection, not only a
    /// pinned pair.
    pub(crate) show_independent_paths: bool,
    pub(crate) hop_distance_cache: hop_distance::HopDistanceCache,

    pub(crate) graph_color_cache: graph_colors::GraphColorCache,
    pub(crate) connectivity_cache: connectivity::ConnectivityCache,
    pub(crate) node_rows: node_list::NodeRows,
    pub(crate) node_sort_scores: node_sort_scores::NodeSortScores,
    pub(crate) range_ring_cache: range_rings::RangeRingCache,

    pub(crate) show_settings_window: bool,
    pub(crate) unit_system: units::UnitSystem,
    pub(crate) show_first_launch_units: bool,
    pub(crate) interface_preferences: InterfacePreferences,
    pub(crate) show_basic_mode_notice: bool,
    pub(crate) show_terrain_settings_window: bool,
    pub(crate) show_layers_drawer: bool,
    pub(crate) layers_drawer_pinned: bool,
    pub(crate) source_tests: source_tests::SourceTests,
    pub(crate) show_gis_export_dialog: bool,
    geojson_link_dialog: Option<ui::geojson_link::GeoJsonLinkDialog>,
    pub(crate) gis_export_options: crate::app::gis_export::GisExportOptions,
    /// Result channel for the in-flight GIS export. File writing runs on a
    /// worker so a large coverage raster never stalls the UI.
    pub(crate) gis_export_rx:
        Option<std::sync::mpsc::Receiver<Result<crate::app::gis_export::GisExportResult, String>>>,
    pub(crate) gis_export_status: Option<Result<crate::app::gis_export::GisExportResult, String>>,
    pub(crate) gis_export_control: crate::export_job::ExportControl,
    pub(crate) web_map_export: ui::web_map_export::WebMapExportDialog,
    pub(crate) vector_overlays: Vec<crate::map::vector_layers::VectorOverlay>,
    pub(crate) vector_import: vector_import::VectorImportState,
    pub(crate) vector_render: vector_render::VectorRenderCache,
    pub(crate) azimuth_targets: ui::windows::AzimuthTargetCache,
    pub(crate) clipboard_tasks: ui::windows::ClipboardTasks,
    pub(crate) coverage_edit_baseline: Option<crate::coverage_workspace::CoverageWorkspace>,
    pub(crate) project_bundle: project_bundle::ProjectBundleState,
    pub(crate) local_data: local_data::LocalDataState,
    pub(crate) task_readiness: task_readiness::TaskReadinessState,
    pub(crate) propagation_settings: crate::engine::propagation::PropagationSettings,
    p1812_draft: Option<crate::engine::p1812_complete::P1812Settings>,
    p1812_recovery: bool,

    pub(crate) node_name_view: NodeNameView,
    pub(crate) link_view_mode: LinkViewMode,
    pub(crate) link_display: link_display::LinkDisplaySettings,
    pub(crate) custom_cache_dir: String,
    pub(crate) active_cache_root: std::path::PathBuf,
    pub(crate) water_vector: Arc<crate::map::water_vector::WaterVectorService>,
    pub(crate) site_finder_water_snapshot:
        Arc<std::sync::Mutex<Option<crate::map::water_vector::WaterVectorSnapshot>>>,
    pub(crate) global_snr_threshold: f64,
    pub(crate) link_sort_mode: LinkSortMode,
    pub(crate) node_sort_mode: NodeSortMode,
    pub(crate) recent_networks: Vec<crate::config::RecentNetwork>,

    // === Undo / Redo ===
    pub(crate) undo_stack: Vec<NetworkCommand>,
    pub(crate) redo_stack: Vec<NetworkCommand>,

    // === Background Processing State ===
    pub(crate) calc_rx: Option<std::sync::mpsc::Receiver<CalcMessage>>,
    pub(crate) calc_cancel: Option<actions::LinkCalculationCancel>,
    pub(crate) ambient_noise_results: std::collections::HashMap<
        crate::graph::models::NodeId,
        crate::engine::ambient_noise::NoiseFloorExplanation,
    >,
    pub(crate) site_score_rx: Option<std::sync::mpsc::Receiver<actions::SiteScoreMessage>>,
    /// Bounded so a completed high-resolution run cannot retain its entire
    /// result set while the UI is busy rendering an earlier frame.
    pub(crate) coverage_tx: std::sync::mpsc::SyncSender<CoverageUpdate>,
    pub(crate) height_study: height_study::HeightStudyState,
    pub(crate) coverage_rx: std::sync::mpsc::Receiver<CoverageUpdate>,
    pub(crate) coverage_cancel_flag: std::sync::Arc<AtomicU64>,
    /// Finished coverage cells. Shared behind an `Arc` so an analysis worker can
    /// take a snapshot of them without a deep copy of every polygon, and without
    /// the million-cell scan it needs running on the UI thread.
    pub(crate) coverage_cache: std::sync::Arc<Vec<HexCell>>,
    /// Color scale and grid belonging to `coverage_cache`, retained while a
    /// replacement run is pending so visual edits cannot restyle old results.
    pub(crate) coverage_visual_style: Option<coverage_visual::CoverageVisualStyle>,
    pub(crate) pending_coverage_visual_style: Option<coverage_visual::CoverageVisualStyle>,
    pub(crate) coverage_cache_mgr:
        std::sync::Arc<std::sync::Mutex<crate::engine::coverage_cache::CoverageCache>>,
    pub(crate) coverage_filter_points: Arc<Vec<(f64, f64, f32)>>,
    pub(crate) coverage_filter_revision: u64,
    pub(crate) best_unit_node_colors:
        std::collections::HashMap<crate::graph::models::NodeId, egui::Color32>,
    /// Owner boundary graph of the coverage currently on the map. Empty until a Best Unit run
    /// finishes; kept so palette edits can re-color without recalculating propagation.
    pub(crate) best_unit_adjacency: crate::app::actions::BestUnitAdjacency,
    /// User-editable Best Unit palette, seeded from `actions::BEST_UNIT_PALETTE`.
    pub(crate) best_unit_palette: Vec<(u8, u8, u8, u8)>,
    pub(crate) show_best_unit_palette_window: bool,
    /// The current coverage layer's mesh and any rebuild running for it.
    pub(crate) coverage_mesh_cache: CoverageMeshSlot,
    pub(crate) coverage_hover: coverage_hover::HoverCache,
    pub(crate) pending_coverage_update: Option<CoverageUpdate>,
    pub(crate) coverage_palette_pending: bool,
    pub(crate) previous_coverage_cache: std::sync::Arc<Vec<HexCell>>,
    pub(crate) processed_coverage_cache: Option<std::sync::Arc<Vec<HexCell>>>,
    pub(crate) coverage_visual_rx: Option<std::sync::mpsc::Receiver<Vec<HexCell>>>,
    /// Set to stop the smoothing worker whose result `coverage_visual_rx` is waiting for.
    pub(crate) coverage_visual_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The dimmed previous-run layer's mesh and any rebuild running for it.
    pub(crate) previous_coverage_mesh_cache: CoverageMeshSlot,
    /// True when `coverage_cache` holds a fully finished coverage rather than
    /// a partial one from a canceled calculation. Only complete coverages are
    /// promoted to the dimmed "stale" layer while the next one computes.
    pub(crate) coverage_cache_complete: bool,
    pub(crate) active_coverage_version: u64,
    pub(crate) coverage_algorithm: CoverageAlgorithm,
    pub(crate) coverage_all_sites: bool,
    pub(crate) coverage_request_preview: bool,
    pub(crate) coverage_display_preview: bool,
    pub(crate) coverage_canceled: bool,
    pub(crate) coverage_backend: crate::coverage_run::CoverageBackend,
    pub(crate) coverage_run_algorithm: CoverageAlgorithm,
    pub(crate) coverage_eta: crate::coverage_eta::CoverageEta,
    pub(crate) coverage_node_progress: (usize, usize),
    pub(crate) coverage_start_time: Option<Instant>,
    pub(crate) is_calculating_coverage: bool,
    /// Which nodes are mid-calculation, for the busy indicator on the map.
    pub(crate) node_work: crate::app::node_work::NodeWorkTracker,
    /// Which step of the coverage run is live, for the segmented progress bar.
    pub(crate) coverage_phases: crate::app::calc_phases::PhaseTracker,
    /// Which step of the link run is live, for the segmented progress bar.
    pub(crate) link_phases: crate::app::calc_phases::PhaseTracker,
    pub(crate) is_calculating: bool,
    /// A link run was superseded since the last whole-network run, so the
    /// current links may be missing some its replacement never recomputed.
    /// Such links must not be saved as one solve's output.
    pub(crate) links_superseded: bool,
    pub(crate) calc_progress: f32,
    pub(crate) calc_start_time: Option<Instant>,
    pub(crate) calc_status: String,
    /// Preflight storage estimates survive later progress messages. Both are
    /// written by calculation workers and only read briefly by the UI.
    pub(crate) link_lidar_storage: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) coverage_lidar_storage: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) show_calculation_dialog: bool,
    pub(crate) calculations_stopped: bool,
    pub(crate) io_tx: Option<std::sync::mpsc::Sender<IoMessage>>,
    pub(crate) io_rx: Option<std::sync::mpsc::Receiver<IoMessage>>,

    pub(crate) coverage_workspace_ready: bool,

    // === Coverage Settings ===
    pub(crate) test_node: NodeProfile,
    pub(crate) coverage_mode: CoverageMode,
    pub(crate) coverage_angular_resolution_deg: f64,

    pub(crate) coverage_blur_radius: usize,
    pub(crate) coverage_use_patterns: bool,
    pub(crate) coverage_min_cluster_size: usize,

    pub(crate) coverage_merge_mode: CoverageMergeMode,
    pub(crate) coverage_opacity: f32,
    pub(crate) coverage_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(crate) coverage_hex_resolution_m: f64,
    pub(crate) coverage_range_m: f64,

    // === Coverage Merging / Styling ===
    pub(crate) show_fade_margin_window: bool,
    pub(crate) show_network_frequency_window: bool,
    frequency_draft: Option<(u64, f64, f64)>,
    pub(crate) show_ambient_noise_window: bool,

    // === Interaction State ===
    pub(crate) dragging_node: Option<DraggingNodeState>,
    pub(crate) lasso_points: Option<Vec<egui::Pos2>>,
    pub(crate) show_new_network_confirm: bool,
    pub(crate) show_delete_nodes_confirm: Option<menu_commands::PendingNodeDeletion>,
    pub(crate) compaction_warning_dismissed: bool,
    pub(crate) show_systems_manager: bool,
    pub(crate) show_node_groups_window: bool,
    pub(crate) groups_edit_baseline:
        Option<Arc<std::collections::HashMap<String, crate::graph::models::NodeGroup>>>,
    pub(crate) new_group_name_draft: String,
    pub(crate) node_group_editor: ui::windows::NodeGroupEditorState,
    pub(crate) node_editor_new_group_draft: String,
    pub(crate) new_group_color_enabled: bool,
    pub(crate) new_group_color_draft: [u8; 4],
    pub(crate) node_group_filter: NodeGroupFilter,
    pub(crate) node_list_group_by_group: bool,
    pub(crate) bulk_add_group_target: crate::graph::models::ImportGroupTarget,
    pub(crate) file_import_group_target: crate::graph::models::ImportGroupTarget,
    pub(crate) online_import_group_target: crate::graph::models::ImportGroupTarget,
    pub(crate) node_import_report: Option<NodeImportReport>,
    pub(crate) show_rm_warnings: Option<Vec<String>>,
    pub(crate) rm_import_collisions: Option<RmImportConflicts>,
    pub(crate) rm_import_no_changes: Option<usize>,
    /// What the last "Import RidgeCast Network" merge did, until the user
    /// dismisses the report.
    pub(crate) network_merge_report: Option<NetworkMergeReport>,
    pub(crate) migration_warning: Option<String>,
    pub(crate) error_dialog: Option<String>,
    pub(crate) settings_save_state: SettingsSaveState,
    pub(crate) cache_budget_state: CacheBudgetState,

    // === GPU Engine ===
    pub(crate) gpu_engine: Option<Arc<crate::engine::gpu::GpuEngine>>,
    pub(crate) gpu_engine_rx:
        Option<std::sync::mpsc::Receiver<Option<Arc<crate::engine::gpu::GpuEngine>>>>,
    pub(crate) has_received_first_chunk_for_version: bool,
    pub(crate) use_gpu_acceleration: bool,

    pub(crate) performance: crate::performance::PerformanceService,
    pub(crate) show_performance_window: bool,

    // === Site Finder ===
    pub(crate) show_site_finder_window: bool,
    pub(crate) site_workbench: ui::site_finder_window::SiteFinderUiState,
    pub(crate) site_finder_exclude_fully_water: bool,
    pub(crate) site_finder_guide_auto_show: bool,
    pub(crate) visible_bounds: Option<(f64, f64, f64, f64)>,
    pub(crate) map_viewport_size: Option<egui::Vec2>,
    pub(crate) map_guide: ui::companion_guide::CompanionGuide,
    pub(crate) map_guide_auto_show: bool,
    pub(crate) node_guide: ui::companion_guide::CompanionGuide,
    pub(crate) node_guide_auto_show: bool,
    pub(crate) tool_guides: ui::tool_guides::ToolGuides,
    pub(crate) tool_guide_auto_show: std::collections::BTreeMap<String, bool>,
    pub(crate) site_finder_suppression_work: site_suppression::Work,
    pub(crate) site_finder_display_suppression: Option<crate::site_export::SiteScoreDisplay>,
    pub(crate) site_finder_radio: crate::engine::site_assumptions::SiteFinderRadioAssumptions,
    pub(crate) site_finder_scan_coverage:
        Option<crate::engine::site_finder::ExistingCoverageSource>,
    pub(crate) site_finder_scan_assumptions:
        Option<Arc<crate::engine::site_assumptions::SiteScanAssumptions>>,
    pub(crate) site_finder_completed_assumptions:
        Option<Arc<crate::engine::site_assumptions::SiteScanAssumptions>>,
    pub(crate) site_finder_results_revision: u64,
    pub(crate) site_finder_top_sites: site_rankings::TopSitesCache,
    pub(crate) site_finder_hover_index: site_hover::HoverCache,
    pub(crate) site_finder_results: Arc<crate::site_results::SiteResults>,
    /// Fine-resolution hexels from recursion/subdivide scans, drawn on top of
    /// the base grid instead of replacing it. Appended coarse-to-fine, so
    /// paint order (base, then this) keeps the finest cells on top.
    pub(crate) site_finder_overlay_results: Arc<crate::site_results::SiteResults>,
    /// Length of `site_finder_overlay_results` when the current overlay scan
    /// started; the scan's finished update replaces everything past this.
    pub(crate) site_finder_overlay_baseline: usize,
    /// Whether the in-flight scan is an overlay (points-based) scan.
    pub(crate) site_finder_scan_is_overlay: bool,
    /// Whether the in-flight scan runs on the GPU (for perf calibration).
    pub(crate) site_finder_scan_uses_gpu: bool,
    /// Coverage range of the in-flight scan, meters (for perf calibration).
    pub(crate) site_finder_scan_range_m: f64,
    /// Cell size of the in-flight scan, meters. Overlay scans run at finer
    /// resolutions than the Evaluation Resolution slider, which they must not
    /// modify.
    pub(crate) site_finder_scan_resolution_m: f64,
    /// Measured throughput of the most recent CPU scan: (cells/sec, range_m
    /// it was measured at). Feeds the runtime estimate label.
    pub(crate) site_finder_perf_cpu: Option<(f64, f64)>,
    /// Measured throughput of the most recent GPU scan: (cells/sec, range_m).
    pub(crate) site_finder_perf_gpu: Option<(f64, f64)>,
    pub(crate) site_finder_terrain_estimate:
        Option<(u64, crate::engine::terrain::TerrainRequestEstimate)>,
    pub(crate) site_finder_terrain_estimate_rx: Option<(
        u64,
        std::sync::mpsc::Receiver<(u64, crate::engine::terrain::TerrainRequestEstimate)>,
    )>,
    pub(crate) site_finder_terrain_estimate_generation: Arc<AtomicU64>,
    pub(crate) site_finder_terrain_estimate_version: u64,
    /// Status updates from a running image export, drained into
    /// `site_finder_status` each frame.
    pub(crate) site_finder_export_rx: Option<std::sync::mpsc::Receiver<String>>,
    pub(crate) site_finder_export_control: crate::export_job::ExportControl,
    pub(crate) site_finder_export_status: Option<String>,
    pub(crate) site_finder_import_epoch: u64,
    pub(crate) site_finder_import_rx: Option<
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
    pub(crate) highlighted_site: Option<SiteFinderResult>,
    pub(crate) site_finder_progress: f32,
    pub(crate) site_finder_status: String,
    pub(crate) site_finder_population_ui: site_finder_population::PopulationUi,
    pub(crate) site_finder_start_time: Option<Instant>,
    pub(crate) site_finder_resolution_m: f64,
    /// Draws one labeled, true-scale example cell in the map viewport. A scan
    /// hides it; changing the evaluation resolution makes it visible again.
    pub(crate) site_finder_show_resolution_preview: bool,
    pub(crate) site_finder_recursion: u32,
    pub(crate) site_finder_current_recursion: u32,
    pub(crate) site_finder_tx: crate::site_results::LatestSender<SiteFinderUpdate>,
    pub(crate) site_finder_rx: crate::site_results::LatestReceiver<SiteFinderUpdate>,
    pub(crate) site_finder_cancel_flag: std::sync::Arc<AtomicU64>,
    pub(crate) site_finder_version: u64,
    pub(crate) site_finder_opacity: f32,
    pub(crate) site_finder_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(crate) site_finder_raster: Option<egui::TextureHandle>,
    pub(crate) site_finder_raster_multiply_pixels: Option<std::sync::Arc<[u8]>>,
    pub(crate) site_finder_raster_size: [u32; 2],
    pub(crate) site_finder_raster_bounds: Option<(f64, f64, f64, f64)>,
    pub(crate) site_finder_vector_cache: Option<crate::app::ui::map::SiteFinderVectorCache>,
    pub(crate) site_finder_vector_work: crate::app::ui::map::SiteFinderVectorWork,
    pub(crate) site_finder_raster_work: crate::app::ui::map::SiteFinderRasterWork,
    pub(crate) site_finder_render_revision: u64,
    /// Skip sample points the current coverage already serves, so scans rank
    /// sites by what they would add. See `site_finder_coverage_cutoff`.
    pub(crate) site_finder_skip_existing_coverage: bool,
    pub(crate) site_finder_existing_coverage_threshold:
        crate::engine::site_finder::ExistingCoverageThreshold,
    /// Cluster suppression blend, 0..=1: 0 = gap-proportional, 1 =
    /// winner-take-all. Only meaningful when `site_finder_cluster_radius > 0`.
    /// See `apply_cluster_suppression`.
    pub(crate) site_finder_jealousy: f32,
    pub(crate) site_finder_show_results_overlay: bool,
    pub(crate) site_finder_use_land_cover: bool,
    pub(crate) site_finder_grade_by_population: bool,
    pub(crate) site_finder_factor_in_ambient_noise: bool,
    pub(crate) site_finder_water_weight: f32,
    pub(crate) site_finder_coastline_attenuation: bool,
    pub(crate) site_finder_water_coastline_distance_km: f32,
    pub(crate) site_finder_cluster_radius: u32,
    pub(crate) site_finder_sample_mode: crate::engine::site_finder::SiteSampleMode,

    // === Map Rendering Options ===
    pub(crate) terrain_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(crate) terrain_opacity: f32,
    pub(crate) show_srtm_options: bool,
    pub(crate) srtm_options: crate::map::srtm::SrtmRenderOptions,
    /// Outline known terrain tiles on the map, colored by cache/download state.
    pub(crate) show_terrain_status_overlay: bool,
    /// Tile Manager mode: terrain tiles become the only selectable thing on the
    /// map, and can be inspected and deleted.
    pub(crate) tile_manager: crate::app::ui::tile_manager::TileManagerState,
    /// Proactively download terrain tiles within coverage range of every node.
    pub(crate) prefetch_coverage_terrain: bool,
    /// Pending "download visible terrain" confirmation: (viewport bounds,
    /// missing tile count, whether the count was capped at the per-request
    /// limit). Set by the side-panel button, cleared by the dialog.
    pub(crate) show_download_area_confirm:
        Option<(crate::engine::terrain::RasterBounds, usize, bool)>,
    pub(crate) download_area_count_rx:
        Option<std::sync::mpsc::Receiver<(crate::engine::terrain::RasterBounds, usize, bool)>>,
    pub(crate) show_land_cover_download_area_confirm:
        Option<(crate::engine::terrain::RasterBounds, usize, bool)>,
    pub(crate) land_cover_download_area_count_rx:
        Option<std::sync::mpsc::Receiver<(crate::engine::terrain::RasterBounds, usize, bool)>>,
    pub(crate) offline_area: offline_area::OfflineArea,
    /// A coverage run held back because the terrain it needs cannot fit in the
    /// tile cache. Resolved by the confirmation dialog.
    pub(crate) pending_coverage_request: Option<PendingCoverageRequest>,
    pub(crate) pending_coverage_terrain:
        Option<ui::coverage_terrain::PendingCoverageTerrainRequest>,
    /// Throttles how often the frame loop re-checks the prefetch tile set.
    pub(crate) last_prefetch_poll: Option<Instant>,
    /// Last observed TerrainManager::terrain_data_version, to detect when new
    /// (usually higher-detail) tiles have finished loading.
    pub(crate) last_terrain_data_version: u64,
    /// Set while a terrain-driven UI refresh is pending its debounce window.
    pub(crate) terrain_refresh_pending_since: Option<Instant>,

    // === Land Cover ===
    pub(crate) land_cover_manager: Arc<crate::engine::landcover::LandCoverManager>,
    pub(crate) land_cover_config: crate::engine::landcover::LandCoverConfig,
    clutter_height_draft: Option<(u8, f64)>,
    pub(crate) show_land_cover_settings: bool,
    pub(crate) show_land_cover_overlay: bool,
    pub(crate) land_cover_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(crate) land_cover_opacity: f32,
    pub(crate) show_dsm_overlay: bool,
    pub(crate) dsm_blend_mode: crate::map::tiles::OverlayBlendMode,
    pub(crate) dsm_overlay_opacity: f32,
    pub(crate) dsm_draw_mode: crate::map::dsm::DsmDrawMode,

    // === Population Data ===
    pub(crate) population_manager: Arc<crate::engine::population::PopulationManager>,
    pub(crate) coverage_population: Option<CoveragePopulation>,
    pub(crate) coverage_population_rx:
        Option<std::sync::mpsc::Receiver<(u64, usize, CoveragePopulation)>>,
    pub(crate) coverage_population_data_revision: usize,
    /// Population data revision the cached noise floors were sampled against.
    /// A WorldPop tile that lands after a run leaves them stale, and nothing
    /// else in the app would notice.
    pub(crate) ambient_noise_population_data_revision: usize,
    pub(crate) coverage_free_space_centers: Arc<Vec<(f64, f64)>>,

    // === Node Addition Dialog ===
    pub(crate) show_add_node_dialog: bool,
    pub(crate) add_node_lat: String,
    pub(crate) add_node_lon: String,
    pub(crate) show_bulk_add_nodes_dialog: bool,
    pub(crate) bulk_add_mode: crate::app::bulk_parse::BulkAddMode,
    pub(crate) bulk_add_pattern: String,
    pub(crate) bulk_add_regex: String,
    pub(crate) bulk_add_regex_options: crate::app::ui::RegexOptions,
    pub(crate) bulk_add_text: String,
    /// Search box in the bulk-add tag picker.
    pub(crate) bulk_add_tag_filter: String,
    /// Caret position, in characters, of the bulk-add pattern box, so picked
    /// tags land where the user was typing instead of at the end.
    pub(crate) bulk_add_caret: Option<usize>,
    /// Caret position, in characters, of the bulk-add raw regex box.
    pub(crate) bulk_add_regex_caret: Option<usize>,
    /// Table format and assignments, rebuilt when the sample row or separator changes.
    pub(crate) bulk_add_table: crate::app::bulk_parse::columns::TableMapping,
    /// Sample metadata `(first_row, max_col_count, delimiter, detected_header)` `bulk_add_table.columns`
    /// was built from, used to notice that the pasted data changed underneath the mapping.
    pub(crate) bulk_add_columns_source: Option<(
        Vec<String>,
        usize,
        crate::app::ui::bulk_tags::Delimiter,
        bool,
    )>,
    pub(crate) bulk_add_manager: crate::app::bulk_parse::BulkParseManager,
    pub(crate) bulk_add_submit: Option<crate::app::ui::menu_bar::BulkSubmit>,

    pub(crate) flash_test_node_until: Option<Instant>,
    /// How generated shortnames are made, shared by every view.
    pub(crate) shortname: crate::graph::models::ShortnameSettings,

    // === Node Sources ===
    pub(crate) node_sources: Vec<NodeSource>,
    pub(crate) show_node_sources_window: bool,
    pub(crate) show_downloads_dialog: bool,
    pub(crate) selected_download_id: Option<String>,
    pub(crate) selected_download_bounds: Option<crate::engine::terrain::RasterBounds>,
    pub(crate) import_filter_regions: String,
    pub(crate) import_filter_viewport: bool,
    pub(crate) import_filter_distance: bool,
    pub(crate) import_filter_distance_km: f64,
    pub(crate) import_role_system_repeater: String,
    pub(crate) import_role_system_room: String,
    pub(crate) import_role_system_companion: String,
    pub(crate) import_role_system_sensor: String,
    pub(crate) import_keep_regionless: bool,
    pub(crate) importing_nodes: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) import_cancel: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) fetched_nodes:
        Arc<std::sync::Mutex<Option<node_source_import::NodeSourceImportResult>>>,
    pub(crate) fetch_error: Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) import_status_logs: Arc<std::sync::Mutex<Vec<String>>>,

    // === Network Analysis ===
    pub(crate) analysis: crate::app::ui::analysis_panel::AnalysisUiState,
    pub(crate) coverage_reports: ui::coverage_reports::CoverageReports,
    pub(crate) packet_delivery: packet_delivery::PacketDeliveryState,
    pub(crate) repeater_path: repeater_path::RepeaterPathState,

    // === About ===
    pub(crate) show_about_window: bool,

    // === Window Size & State Persistence ===
    pub(crate) needs_initial_resize: bool,
    pub(crate) needs_initial_fit: Option<(f64, f64, f64, f64)>,
    pub(crate) last_window_width: f32,
    pub(crate) last_window_height: f32,
    pub(crate) last_window_maximized: bool,
    pub(crate) window_config_dirty_time: Option<std::time::Instant>,
}

impl eframe::App for RidgeCastApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        if !self.document_ui_sealed() && crate::desktop_activation::take_request(ctx) {
            if self.open_shared_network_form() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else {
                crate::desktop_activation::defer_request(ctx);
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        if self.network_document.allow_close
            || !ctx.input(|input| input.viewport().close_requested())
        {
            return;
        }

        // Intercept native close requests even while shutdown is already draining.
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if !self.document_ui_sealed()
            && self.network_close_rx.is_none()
            && !self.show_new_network_confirm
        {
            self.request_quit(ctx);
        }
    }

    /// The main UI rendering loop, called by egui at every frame.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui::tool_guides::begin_frame(ui.ctx());
        crate::engine::terrain::register_main_thread();
        self.apply_initial_window_size(ui);
        if self.document_ui_sealed() {
            // Only poll the close/install controllers while draining. Other
            // worker replies can enqueue persistence or authored changes.
            if self.updates.installing {
                self.show_updates(ui.ctx());
            }
            self.poll_document_save(ui.ctx());
            self.show_document_shutdown(ui.ctx());
            return;
        }
        if let Some(error) = ui::open_path::take_open_error() {
            self.error_dialog = Some(error);
        }
        self.process_background_messages(ui.ctx());
        self.poll_vector_import(ui.ctx());
        self.poll_project_bundle(ui.ctx());
        self.poll_local_data(ui.ctx());
        self.poll_task_readiness(ui.ctx());
        self.show_updates(ui.ctx());
        self.poll_document_save(ui.ctx());
        self.poll_online_network(ui.ctx());
        self.poll_new_network(ui.ctx());
        self.poll_menu_files(ui.ctx());
        self.poll_node_health(ui.ctx());
        if self.document_ui_sealed() {
            // Independent egui windows do not inherit the root Ui's disabled
            // state. Stop rendering authored controls once closing is sealed.
            self.show_document_shutdown(ui.ctx());
            return;
        }
        self.begin_coverage_edit();
        let document_controls_disabled = self.network_close_rx.is_some()
            || self.show_new_network_confirm
            || self.network_document.loading
            || self.updates.installing
            || self.document_save.shutdown.is_some()
            || (self.network_document.transition.is_some()
                && (self.document_save.is_saving() || self.online_networks.is_saving()));
        if document_controls_disabled {
            ui.disable();
        }
        if self.show_first_launch_units {
            self.update_window_title(ui.ctx());
            self.show_unit_choice_dialog(ui);
            return;
        }
        if !self.settings_save_state.pending.is_empty() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
        self.poll_analysis();
        self.poll_packet_delivery(ui.ctx());
        self.poll_repeater_path(ui.ctx());
        self.poll_tile_manager(ui.ctx());
        self.amateur.poll(ui.ctx());
        self.maybe_prefetch_coverage_tiles();
        self.refresh_ui_on_new_terrain(ui.ctx());
        if !document_controls_disabled {
            self.handle_global_shortcuts(ui);
        }
        self.show_add_node_dialog(ui);
        self.show_bulk_add_nodes_dialog(ui);
        self.show_compaction_warning(ui);
        self.show_status_bar(ui);
        self.show_top_menu_bar(ui);
        self.poll_connectivity(ui.ctx());
        if !self.is_calculating && self.background_prewarm_allowed(ui.ctx()) {
            self.graph_color_cache.warm_base(
                &self.mesh,
                &self.network_document,
                self.global_snr_threshold,
                ui.ctx(),
            );
        }
        self.show_fade_margin_settings(ui);
        self.show_network_frequency_settings(ui);
        self.show_ambient_noise_settings(ui);
        self.handle_fetch_errors();
        self.show_node_sources_window(ui);
        self.show_amateur_window(ui);
        self.show_downloads_dialog(ui);
        self.show_importing_nodes_window(ui);
        self.show_land_cover_settings(ui);
        self.show_site_finder_window(ui);
        let benchmark_navigation = ui::performance_window::show(
            ui.ctx(),
            &mut self.show_performance_window,
            &mut self.performance,
            &self.propagation_settings,
            self.gpu_engine.clone(),
            ui::performance_window::ActiveCalculations {
                links: self.is_calculating,
                amateur_links: self.amateur.candidate_link_worker_active(),
                coverage: self.is_calculating_coverage,
                site_finder: self.site_finder_start_time.is_some(),
            },
        );
        self.show_calculation_dialog |= benchmark_navigation.calculation_progress;
        self.show_site_finder_window |= benchmark_navigation.site_finder;
        self.show_side_panel(ui);
        self.show_map_panel(ui);
        self.show_tile_manager_window(ui);
        let edit_rect = self.show_edit_node_window(ui);
        let bulk_rect = self.show_bulk_edit_nodes_window(ui);
        self.show_node_guide(ui.ctx(), edit_rect.or(bulk_rect));
        self.show_calculation_dialog(ui);
        self.show_evaluated_link_window(ui);
        self.show_ruler_profile_window(ui);
        self.show_settings_window(ui);
        self.show_basic_mode_notice_dialog(ui);
        self.show_terrain_settings_window(ui);
        self.show_best_unit_palette_window(ui);
        self.show_link_view_settings(ui);
        self.show_systems_manager(ui);
        self.show_node_groups_manager(ui);
        self.show_node_import_report(ui);
        self.show_import_warnings(ui);
        self.show_rm_import_collisions(ui);
        self.show_rm_import_no_changes(ui);
        self.show_network_merge_report(ui);
        self.show_migration_warning(ui);
        self.show_error_dialog(ui);
        self.show_online_dialog(ui.ctx());
        self.show_cache_budget_warning(ui);
        self.show_settings_save_error(ui);
        self.show_selected_link_window(ui);
        self.show_best_paths_dialog(ui);
        self.show_repeater_path_window(ui);
        self.show_analysis_window(ui);
        self.show_coverage_reports(ui.ctx());
        self.show_packet_delivery_window(ui);
        self.show_about_window(ui);
        self.show_new_network_confirm(ui);
        if self.document_ui_sealed() {
            // The confirmation may start closing in this frame. Do not enqueue
            // window settings or render further editors after the drain starts.
            self.show_document_shutdown(ui.ctx());
            return;
        }
        self.show_download_area_confirm(ui);
        self.show_land_cover_download_area_confirm(ui);
        self.show_offline_area_window(ui);
        self.show_coverage_cache_warning(ui);
        self.show_missing_coverage_terrain(ui);
        self.show_coverage_export_window(ui);
        self.show_height_study_window(ui);
        self.show_gis_export_dialog(ui.ctx());
        self.show_web_map_export_dialog(ui.ctx());
        self.show_geojson_link_export(ui.ctx());
        self.show_bundle_adoption(ui.ctx());
        self.show_local_data(ui.ctx());
        self.show_task_readiness(ui.ctx());
        self.show_delete_nodes_confirm(ui);
        if self
            .tool_guides
            .show(ui.ctx(), &mut self.tool_guide_auto_show)
        {
            self.save_map_settings();
        }

        self.handle_selection_change(ui);
        self.poll_online_workspace(ui.ctx());
        self.maybe_start_selected_ham_link_analysis(ui.ctx().clone());
        self.save_window_config(ui);
        self.observe_document(ui.ctx());
        self.show_document_recovery(ui.ctx());
        self.update_window_title(ui.ctx());
    }

    fn on_exit(&mut self) {
        // Normal close is authorized only after the asynchronous shutdown drain.
        // Recovery is already persisted during editing; no I/O blocks this hook.
    }
}

/// Title bar text for the open network; "Untitled" when it has no file yet.
pub(crate) fn window_title(path: Option<&std::path::Path>) -> String {
    let filename = path
        .map(|path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
        })
        .unwrap_or_else(|| "Untitled".into());
    format!("RidgeCast {} — {filename}", crate::version::PKG_VERSION)
}

impl RidgeCastApp {
    /// Returns the active [`InterfaceLevel`] configured for `surface`.
    pub(crate) fn surface_level(&self, surface: UiSurface) -> InterfaceLevel {
        self.interface_preferences.level_for(surface)
    }

    pub(crate) fn effective_link_view_mode(&self) -> LinkViewMode {
        self.link_view_mode.for_viewport(
            self.surface_level(UiSurface::MapViewport)
                .allows(InterfaceLevel::Advanced),
        )
    }

    pub(crate) fn effective_view_mode(&self) -> ViewMode {
        if self
            .surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
        {
            self.view_mode.clone()
        } else {
            ViewMode::Global
        }
    }

    pub(crate) fn effective_node_icon_view(&self) -> NodeIconView {
        if self
            .surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
        {
            self.node_icon_view
        } else {
            NodeIconView::ConnectivityHealth
        }
    }

    pub(crate) fn effective_node_sort_mode(&self) -> NodeSortMode {
        if self
            .surface_level(UiSurface::NetworkPanel)
            .allows(InterfaceLevel::Advanced)
        {
            self.node_sort_mode
        } else {
            match self.node_sort_mode {
                NodeSortMode::HarmonicConnectivity
                | NodeSortMode::SiteScoreArea
                | NodeSortMode::SiteScorePopulation => NodeSortMode::Alphabetical,
                other => other,
            }
        }
    }

    pub(crate) fn effective_show_amateur_overlay(&self) -> bool {
        self.surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
            && self.amateur.show_overlay
    }

    pub(crate) fn effective_show_land_cover_overlay(&self) -> bool {
        self.surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
            && self.show_land_cover_overlay
    }

    pub(crate) fn effective_show_dsm_overlay(&self) -> bool {
        self.surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
            && self.show_dsm_overlay
            && self.propagation_settings.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && self.propagation_settings.itm_dsm.enabled()
    }

    pub(crate) fn effective_show_independent_paths(&self) -> bool {
        self.surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
            && self.show_independent_paths
    }

    pub(crate) fn effective_show_site_finder_overlay(&self) -> bool {
        (self.show_site_finder_window
            || self
                .surface_level(UiSurface::MapViewport)
                .allows(InterfaceLevel::Advanced))
            && self.site_finder_show_results_overlay
    }

    pub(crate) fn effective_show_vector_overlays(&self) -> bool {
        self.surface_level(UiSurface::MapViewport)
            .allows(InterfaceLevel::Advanced)
    }

    /// Sends a title command only when the text (including the unsaved `*`
    /// marker) changed, so it is not re-issued every frame.
    fn update_window_title(&mut self, ctx: &egui::Context) {
        let mut title = match self.online_networks.title() {
            Some(name) => format!("RidgeCast {} — {name}", env!("CARGO_PKG_VERSION")),
            None => window_title(self.current_network_path.as_deref()),
        };
        if self.document_save.dirty {
            title.push_str(" *");
        }
        if title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_window_title = title;
        }
    }
}

#[cfg(test)]
mod hex_cell_tests {
    use super::*;

    /// Builds a cell's corners exactly as the coverage calculation does, so this
    /// test fails if that construction and `center` ever disagree about which
    /// element of the pair is latitude.
    fn cell_at(lat: f64, lon: f64, radius_m: f64) -> HexCell {
        let lat_to_m = 111_320.0;
        let lon_to_m = 111_320.0 * lat.to_radians().cos();
        let polygon = (0..6)
            .map(|i| {
                let radians = (60.0 * f64::from(i) - 30.0f64).to_radians();
                (
                    lat + (radius_m * radians.sin()) / lat_to_m,
                    lon + (radius_m * radians.cos()) / lon_to_m,
                )
            })
            .collect();
        HexCell {
            polygon,
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn center_recovers_the_latitude_and_longitude_a_cell_was_built_around() {
        // Deliberately far from the equator and at a negative longitude, where a
        // swap produces a plainly wrong point rather than a plausible one.
        let (lat, lon) = (47.62, -122.35);
        let (center_lat, center_lon) = cell_at(lat, lon, 50.0).center();
        assert!(
            (center_lat - lat).abs() < 1e-9,
            "latitude came back as {center_lat}, expected {lat}"
        );
        assert!(
            (center_lon - lon).abs() < 1e-9,
            "longitude came back as {center_lon}, expected {lon}"
        );
    }

    #[test]
    fn center_returns_latitude_first() {
        // A cell whose two coordinates cannot be confused for one another.
        let (lat, lon) = (10.0, -80.0);
        let (center_lat, center_lon) = cell_at(lat, lon, 25.0).center();
        assert!(center_lat > 0.0 && center_lat < 20.0, "{center_lat}");
        assert!(center_lon < -70.0, "{center_lon}");
    }

    #[test]
    fn an_empty_polygon_does_not_divide_by_zero() {
        let empty = HexCell {
            polygon: Vec::new(),
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: false,
            best_unit: None,
        };
        assert_eq!(empty.center(), (0.0, 0.0));
    }
}
