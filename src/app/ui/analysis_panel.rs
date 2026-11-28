//! The `Analysis` menu's window: parameters, background execution, and results.
//!
//! Every analysis runs on a worker thread against an immutable
//! [`NetworkSnapshot`], even the graph-only ones that finish in microseconds at
//! 150 nodes. That is deliberate: it means one code path carries progress,
//! cancellation, and staleness for all of them, and no analysis can ever block
//! the egui update loop as the heavier phases land.

use super::window_layout;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use eframe::egui;

use crate::analysis::builder::{SnapshotOptions, build_snapshot_cancellable, margin_policy};
use crate::analysis::candidates::CandidateEvaluation;
use crate::analysis::connectivity::{BackboneConnectivityResult, analyze_backbone_connectivity};
use crate::analysis::disjoint::{
    DisjointMode, IndependentRouteRequest, IndependentRouteResult, independent_routes,
};
use crate::analysis::jobs::{AnalysisError, CancellationToken};
use crate::analysis::resilience::{ResilienceResult, analyze_articulation_points};
use crate::analysis::routing::{
    RouteObjective, RouteRequest, RouteResult, WeakestLinkResult, analyze_weakest_link,
    find_best_route, find_best_routes_cancellable,
};
use crate::analysis::service::ServiceImpactSummary;
use crate::analysis::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use crate::analysis::sweep::{
    FailureOptions, NMinusOneResult, ServiceDirection, SweepScope, backbone_service_state,
    component_sizes_excluding, mutual_neighbors, n_minus_one_sweep, resolve_backbone,
};
use crate::analysis::throughput::{
    PacketProfile, ThroughputModel, ThroughputRequest, ThroughputResult, estimate_route_throughput,
};
use crate::analysis::warnings::AnalysisWarning;
use crate::analysis::{
    assumptions::{AnalysisProfile, CandidateWeights, DirectedLinkAssumption},
    facilities::{Facility, FacilityIndex},
};
use crate::app::RidgeCastApp;
use crate::graph::models::NodeId;

/// Which analysis a run is producing. Also names the result panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnalysisKindUi {
    BackboneConnectivity,
    CriticalNodes,
    NMinusOneSweep,
    BestRoute,
    BestPaths,
    IndependentRoutes,
    Throughput,
    NodeFailure,
    PopulationService,
    FacilityService,
    RankCandidates,
}

impl AnalysisKindUi {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::BackboneConnectivity => "Backbone Connectivity",
            Self::CriticalNodes => "Critical Nodes / Articulation Points",
            Self::NMinusOneSweep => "Single-Node Failure Sweep (N-1)",
            Self::BestRoute => "Best Route",
            Self::BestPaths => "Best 5 Routes",
            Self::IndependentRoutes => "Independent Routes",
            Self::Throughput => "End-to-End Throughput",
            Self::NodeFailure => "Selected Node Failure",
            Self::PopulationService => "Population Service",
            Self::FacilityService => "Critical Facility Service",
            Self::RankCandidates => "Rank Candidate Sites",
        }
    }

    /// Whether the command reads the coverage raster. Building that index is
    /// `O(cells)`, so the graph-only commands must not pay for it.
    fn needs_coverage(self) -> bool {
        matches!(
            self,
            Self::PopulationService
                | Self::FacilityService
                | Self::RankCandidates
                | Self::NMinusOneSweep
        )
    }

    /// Whether the command acts on exactly one selected node.
    fn needs_single_node(self) -> bool {
        matches!(
            self,
            Self::NodeFailure | Self::PopulationService | Self::FacilityService
        )
    }

    /// Whether the command needs a source and destination node.
    fn needs_pair(self) -> bool {
        matches!(
            self,
            Self::BestRoute | Self::BestPaths | Self::IndependentRoutes | Self::Throughput
        )
    }
}

/// A finished route, with the bottleneck and throughput work that always
/// accompanies it, so one `Best Route` run answers the best route, its weakest link and its
/// end-to-end throughput.
pub(crate) struct RouteOutcome {
    pub route: RouteResult,
    pub weakest: WeakestLinkResult,
    pub throughput: ThroughputResult,
}

/// The effect of removing one node, composed from the sweep primitives.
pub(crate) struct FailureOutcome {
    pub failed_node: NodeIx,
    pub newly_disconnected: Vec<NodeIx>,
    pub baseline_connected: usize,
    pub surviving_connected: usize,
    pub components_before: usize,
    pub components_after: usize,
    pub largest_component_after: usize,
    pub backbone_remaining: usize,
}

const ANALYSIS_PAGE_ROWS: usize = 100;

pub(crate) fn analysis_result_page(
    ui: &mut egui::Ui,
    id: egui::Id,
    rows: usize,
) -> std::ops::Range<usize> {
    let pages = rows.div_ceil(ANALYSIS_PAGE_ROWS).max(1);
    let mut page = ui
        .data(|data| data.get_temp::<usize>(id))
        .unwrap_or(0)
        .min(pages - 1);
    if pages > 1 {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(page > 0, egui::Button::new("Previous page"))
                .on_hover_text("Show the preceding result rows. Paging does not change report totals or CSV output.")
                .clicked()
            {
                page -= 1;
            }
            ui.label(format!("Page {} of {pages} · {rows} rows", page + 1));
            if ui
                .add_enabled(page + 1 < pages, egui::Button::new("Next page"))
                .on_hover_text("Show the next result rows. Paging does not change report totals or CSV output.")
                .clicked()
            {
                page += 1;
            }
        });
    }
    ui.data_mut(|data| data.insert_temp(id, page));
    analysis_page_range(rows, page)
}

fn analysis_page_range(rows: usize, page: usize) -> std::ops::Range<usize> {
    let start = page.min(rows.div_ceil(ANALYSIS_PAGE_ROWS).max(1) - 1) * ANALYSIS_PAGE_ROWS;
    start..start.saturating_add(ANALYSIS_PAGE_ROWS).min(rows)
}

/// Whole-result directional totals prepared on the analysis worker.
pub(crate) struct ConnectivityDisplay {
    raw: BackboneConnectivityResult,
    disconnected: [usize; 3],
}

impl ConnectivityDisplay {
    fn prepare(raw: BackboneConnectivityResult) -> Self {
        let mut disconnected = [0; 3];
        for status in &raw.statuses {
            disconnected[0] += usize::from(!status.downlink_reachable);
            disconnected[1] += usize::from(!status.uplink_reachable);
            disconnected[2] += usize::from(!status.two_way_reachable);
        }
        Self { raw, disconnected }
    }

    fn disconnected_count(&self, direction: ServiceDirection) -> usize {
        self.disconnected[match direction {
            ServiceDirection::Downlink => 0,
            ServiceDirection::Uplink => 1,
            ServiceDirection::TwoWay => 2,
        }]
    }
}

impl std::ops::Deref for ConnectivityDisplay {
    type Target = BackboneConnectivityResult;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

/// Display-only metadata; the analysis model and CSV retain failed-node order.
pub(crate) struct SweepDisplay {
    raw: NMinusOneResult,
    order: Vec<usize>,
    worst: Option<usize>,
    has_demand: bool,
}

impl SweepDisplay {
    fn prepare(raw: NMinusOneResult) -> Self {
        let mut order: Vec<_> = (0..raw.rows.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            raw.rows[b]
                .severity
                .total_cmp(&raw.rows[a].severity)
                .then_with(|| raw.rows[a].failed_node.cmp(&raw.rows[b].failed_node))
        });
        let worst = order.first().copied();
        let has_demand = raw
            .rows
            .iter()
            .any(|row| row.coverage_cells_lost.is_some() || row.population_lost.is_some());
        Self {
            order,
            worst,
            has_demand,
            raw,
        }
    }

    fn page_range(&self, page: usize) -> std::ops::Range<usize> {
        analysis_page_range(self.order.len(), page)
    }
}

impl std::ops::Deref for SweepDisplay {
    type Target = NMinusOneResult;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

fn sweep_table_ui(ui: &mut egui::Ui, result: &SweepDisplay, names: &[String], page: usize) {
    egui::Grid::new("sweep_grid")
        .striped(true)
        .num_columns(if result.has_demand { 6 } else { 4 })
        .show(ui, |ui| {
            ui.strong("Failed node");
            ui.strong("Strands");
            ui.strong("Largest piece");
            ui.strong("Pieces");
            if result.has_demand {
                ui.strong("People affected");
                ui.strong("Cells lost");
            }
            ui.end_row();
            for &index in &result.order[result.page_range(page)] {
                let row = &result.rows[index];
                ui.label(
                    names
                        .get(usize::from(row.failed_node))
                        .map_or("?", String::as_str),
                );
                ui.label(row.newly_disconnected.to_string());
                ui.label(row.largest_component_after.to_string());
                ui.label(row.components_after.to_string());
                if result.has_demand {
                    ui.label(
                        row.population_lost
                            .map(|people| format!("{people:.0}"))
                            .unwrap_or_else(|| "-".into()),
                    );
                    ui.label(
                        row.coverage_cells_lost
                            .map(|cells| cells.to_string())
                            .unwrap_or_else(|| "-".into()),
                    );
                }
                ui.end_row();
            }
        });
}

/// The result payload for each analysis kind; boxed where large so the enum stays small.
pub(crate) enum AnalysisOutcome {
    Connectivity(Box<ConnectivityDisplay>),
    Critical(Box<ResilienceResult>),
    Sweep(Box<SweepDisplay>),
    Route(Box<RouteOutcome>),
    Routes(Vec<RouteResult>),
    Independent(Box<IndependentRouteResult>),
    Failure(Box<FailureOutcome>),
    Service(Box<ServiceImpactSummary>),
    Candidates(Vec<CandidateEvaluation>),
}

#[derive(serde::Serialize)]
struct RouteEndpoints {
    source_id: NodeId,
    source_name: String,
    destination_id: NodeId,
    destination_name: String,
}

impl RouteEndpoints {
    fn label(&self) -> String {
        format!("{} → {}", self.source_name, self.destination_name)
    }
}

/// Sent from the worker thread to the UI over `AnalysisUiState::rx` and drained by
/// `poll_analysis`. `Done` carries everything the result view needs so the UI never has to read
/// the live mesh to render it.
enum AnalysisMessage {
    Progress {
        phase: &'static str,
        completed: u64,
        total: Option<u64>,
    },
    Done {
        outcome: Box<AnalysisOutcome>,
        names: Vec<String>,
        route_endpoints: Option<RouteEndpoints>,
        warnings: Vec<AnalysisWarning>,
        duration_ms: u128,
        csv: std::sync::Arc<String>,
        json: std::sync::Arc<String>,
    },
    Failed(String),
}

/// Everything the Analysis window owns. Held as a single field on
/// [`RidgeCastApp`] so this feature adds one line to the app struct.
pub(crate) struct AnalysisUiState {
    restored_profile: Option<AnalysisProfile>,
    pub latency_ms_per_hop: Option<f32>,
    profile_name: String,
    candidate_weights: CandidateWeights,
    candidate_route_source: Option<crate::graph::models::NodeId>,
    candidate_route_destination: Option<crate::graph::models::NodeId>,
    editing_inputs: bool,
    link_inputs_json: std::sync::Arc<String>,
    facility_inputs_json: std::sync::Arc<String>,
    input_import_rx: Option<Receiver<AuthoredInputsMessage>>,
    input_import_cancel: Option<CancellationToken>,
    clipboard_rx: Option<Receiver<Result<(), String>>>,
    outcome_csv: std::sync::Arc<String>,
    outcome_json: std::sync::Arc<String>,
    pending_profile: Option<AnalysisProfile>,
    outcome_profile: Option<AnalysisProfile>,
    pending_propagation: Option<crate::engine::propagation::PropagationSettings>,
    pending_land_cover: Option<crate::engine::landcover::LandCoverConfig>,
    outcome_propagation: Option<crate::engine::propagation::PropagationSettings>,
    outcome_land_cover: Option<crate::engine::landcover::LandCoverConfig>,
    pub show_window: bool,
    pub show_best_paths_dialog: bool,

    // --- Parameters ---
    /// Minimum fade margin a link needs before analysis will route over it.
    pub minimum_margin_db: f64,
    pub direction: ServiceDirection,
    route_swap: Option<(u64, (NodeId, NodeId))>,
    pub objective: RouteObjective,
    pub disjoint_mode: DisjointMode,
    /// Assumed PHY payload rate in kbit/s. Zero means "unknown", which makes
    /// every throughput figure report Not available instead of a made-up number.
    pub phy_rate_kbps: f64,
    pub exact_contention: bool,
    pub sweep_articulation_only: bool,

    // --- Run state ---
    rx: Option<Receiver<AnalysisMessage>>,
    cancel: Option<CancellationToken>,
    pub running: Option<AnalysisKindUi>,
    progress: Option<(&'static str, u64, Option<u64>)>,
    started_at: Option<Instant>,

    // --- Last result ---
    pub outcome: Option<AnalysisOutcome>,
    pub outcome_kind: Option<AnalysisKindUi>,
    /// Names arrive with the successful worker result, so a failed run cannot
    /// leave the previous result rendered against another snapshot's names.
    outcome_names: Vec<String>,
    outcome_route_endpoints: Option<RouteEndpoints>,
    outcome_direction: ServiceDirection,
    pending_direction: ServiceDirection,
    /// Fingerprint and policy text are held pending for the same reason as the
    /// names: a run that fails must not relabel the result still on screen with
    /// its own assumptions, nor clear that result's stale badge.
    outcome_fingerprint: u64,
    pending_fingerprint: u64,
    outcome_duration_ms: u128,
    outcome_policy: String,
    pending_policy: String,
    warnings: Vec<AnalysisWarning>,
    error: Option<String>,
}

impl Default for AnalysisUiState {
    fn default() -> Self {
        Self {
            restored_profile: None,
            latency_ms_per_hop: None,
            profile_name: "Network assumptions".into(),
            candidate_weights: CandidateWeights::default(),
            candidate_route_source: None,
            candidate_route_destination: None,
            editing_inputs: false,
            link_inputs_json: Default::default(),
            facility_inputs_json: Default::default(),
            input_import_rx: None,
            input_import_cancel: None,
            clipboard_rx: None,
            outcome_csv: Default::default(),
            outcome_json: Default::default(),
            pending_profile: None,
            outcome_profile: None,
            pending_propagation: None,
            pending_land_cover: None,
            outcome_propagation: None,
            outcome_land_cover: None,
            show_window: false,
            show_best_paths_dialog: false,
            minimum_margin_db: 0.0,
            direction: ServiceDirection::TwoWay,
            route_swap: None,
            objective: RouteObjective::FewestHops,
            disjoint_mode: DisjointMode::Node,
            phy_rate_kbps: default_phy_rate_kbps(),
            exact_contention: false,
            sweep_articulation_only: false,
            rx: None,
            cancel: None,
            running: None,
            progress: None,
            started_at: None,
            outcome: None,
            outcome_kind: None,
            outcome_names: Vec::new(),
            outcome_route_endpoints: None,
            outcome_direction: ServiceDirection::TwoWay,
            pending_direction: ServiceDirection::TwoWay,
            outcome_fingerprint: 0,
            pending_fingerprint: 0,
            outcome_duration_ms: 0,
            outcome_policy: String::new(),
            pending_policy: String::new(),
            warnings: Vec::new(),
            error: None,
        }
    }
}

impl AnalysisUiState {
    /// The link-eligibility rule derived from the minimum margin setting.
    fn policy(&self) -> LinkPolicy {
        margin_policy(self.minimum_margin_db)
    }

    /// Snapshot settings for a run. A zero PHY rate becomes `None`, which is what makes
    /// throughput report Not available rather than a number derived from zero.
    fn snapshot_options(&self, fingerprint: u64) -> SnapshotOptions {
        SnapshotOptions {
            nominal_phy_rate_bps: (self.phy_rate_kbps > 0.0)
                .then_some(self.phy_rate_kbps * 1_000.0),
            latency_ms_per_hop: self.latency_ms_per_hop,
            ..SnapshotOptions::at_revision(fingerprint)
        }
    }

    /// One-line statement of the assumptions a result was computed under, shown with it.
    fn describe_policy(&self) -> String {
        let rate = if self.phy_rate_kbps > 0.0 {
            format!("{:.2} kbit/s assumed PHY rate", self.phy_rate_kbps)
        } else {
            "no PHY rate".to_string()
        };
        format!(
            "profile {:?}: links ≥ {:.1} dB margin, {} service, {rate}, delay {}",
            self.profile_name,
            self.minimum_margin_db,
            match self.direction {
                ServiceDirection::Downlink => "downlink",
                ServiceDirection::Uplink => "uplink",
                ServiceDirection::TwoWay => "two-way",
            },
            self.latency_ms_per_hop
                .map(|delay| format!("{delay} ms/hop"))
                .unwrap_or_else(|| "unknown".into())
        )
    }

    /// Display name from the names captured with the shown result, not the live mesh.
    fn name_of(&self, node: NodeIx) -> &str {
        self.outcome_names
            .get(usize::from(node))
            .map(String::as_str)
            .unwrap_or("<unknown>")
    }

    /// The saved form of the current parameters. Unlike `snapshot_options`, an unknown rate is
    /// stored as `Some(0.0)` rather than `None`.
    fn profile(&self) -> AnalysisProfile {
        AnalysisProfile {
            name: self.profile_name.clone(),
            minimum_margin_db: self.minimum_margin_db,
            direction: self.direction,
            objective: self.objective,
            disjoint_mode: self.disjoint_mode,
            // 0 is the "Unknown" preset; store it as no rate, as `snapshot_options` does.
            phy_rate_bps: (self.phy_rate_kbps > 0.0).then_some(self.phy_rate_kbps * 1000.0),
            latency_ms_per_hop: self.latency_ms_per_hop,
            exact_contention: self.exact_contention,
            sweep_articulation_only: self.sweep_articulation_only,
            candidate_weights: self.candidate_weights,
            ..Default::default()
        }
    }
}

/// Result of the background work on user-authored link/facility JSON: `Editor` is text to load
/// into the editor, `Applied` is validated data to install on the mesh.
enum AuthoredInputsReply {
    Editor {
        links: std::sync::Arc<String>,
        facilities: std::sync::Arc<String>,
    },
    Applied {
        links: std::sync::Arc<Vec<DirectedLinkAssumption>>,
        facilities: Option<std::sync::Arc<Vec<Facility>>>,
    },
}
/// Largest analysis input JSON (links or facilities) the panel will read or edit.
const MAX_ANALYSIS_JSON_BYTES: usize = 16 * 1024 * 1024;

/// `(network document epoch, revision, reply)`; `poll_analysis` discards the reply if the
/// document has moved on since the work was requested.
type AuthoredInputsMessage = (u64, u64, Result<AuthoredInputsReply, String>);

/// Payload bit rate of a LoRa configuration, in kbit/s.
///
/// `Rb = SF * (BW / 2^SF) * 4 / (4 + CR)`. Each chirp carries `SF` bits, the
/// symbol rate is `BW / 2^SF`, and forward error correction costs the coding
/// ratio. Computed rather than written as a bare constant so a preset can be
/// checked against the modulation settings on a radio's own screen.
fn lora_kbit_per_second(
    spreading_factor: u32,
    bandwidth_khz: f64,
    coding_rate_denominator: u32,
) -> f64 {
    let symbol_rate = bandwidth_khz * 1000.0 / (1u32 << spreading_factor) as f64;
    let coding_ratio = 4.0 / coding_rate_denominator as f64;
    f64::from(spreading_factor) * symbol_rate * coding_ratio / 1000.0
}

/// A named radio configuration and the payload rate it delivers.
struct PhyRatePreset {
    label: &'static str,
    /// The modulation settings the rate is derived from, shown on hover.
    detail: String,
    kbit_per_second: f64,
}

/// Presets covering the stacks RidgeCast is normally used to plan.
///
/// MeshCore and Meshtastic pick opposite trade-offs from the same modulation:
/// MeshCore's narrow, lightly spread channel carries roughly twice the rate of
/// LongFast's wide, heavily spread one, over a shorter usable path.
fn phy_rate_presets() -> Vec<PhyRatePreset> {
    vec![
        PhyRatePreset {
            label: "MeshCore default",
            detail: "LoRa SF7, 50 kHz bandwidth, coding rate 4/5 (US default)".to_string(),
            kbit_per_second: lora_kbit_per_second(7, 50.0, 5),
        },
        PhyRatePreset {
            label: "Meshtastic LongFast",
            detail: "LoRa SF11, 250 kHz bandwidth, coding rate 4/5".to_string(),
            kbit_per_second: lora_kbit_per_second(11, 250.0, 5),
        },
        PhyRatePreset {
            label: "APRS 1200 baud",
            detail: "AFSK on 2 m, the usual VHF packet rate. 1200 baud carries 1200 bit/s."
                .to_string(),
            kbit_per_second: 1.2,
        },
        PhyRatePreset {
            label: "APRS 9600 baud",
            detail: "G3RUH FSK, the usual higher-rate packet mode. 9600 baud carries 9600 bit/s."
                .to_string(),
            kbit_per_second: 9.6,
        },
        PhyRatePreset {
            label: "Unknown",
            detail: "Report throughput as Not available rather than assuming a rate.".to_string(),
            kbit_per_second: 0.0,
        },
    ]
}

/// The rate a fresh session assumes: MeshCore's US default modulation, matching
/// this application's default 910.525 MHz network frequency.
fn default_phy_rate_kbps() -> f64 {
    lora_kbit_per_second(7, 50.0, 5)
}

/// One precondition of an analysis command, and whether it currently holds.
struct Requirement {
    met: bool,
    /// A required condition blocks the command; an optional one only degrades
    /// the result, and the tooltip labels it as such.
    required: bool,
    text: String,
}

/// Fingerprints the parts of a mesh an analysis depends on.
///
/// Graph mutation identity and frequency are read in constant time. Authored
/// configuration, document replacement and geodata revisions are combined by
/// `analysis_fingerprint`, so checking a live worker never traverses its graph.
fn fingerprint_of(mesh: &crate::graph::routing::MeshNetwork) -> u64 {
    mesh.topology_revision()
        .wrapping_add(mesh.frequency_mhz.to_bits().rotate_left(7))
}

/// Whether a coverage merge mode records which node serves each cell.
///
/// Mirrors the condition in the coverage calculation that decides whether to
/// collect per-cell margins at all; the analyses that weigh coverage by demand
/// have nothing to read without it.
fn records_serving_nodes(mode: crate::app::CoverageMergeMode) -> bool {
    use crate::app::CoverageMergeMode as Mode;
    matches!(
        mode,
        Mode::BestUnit | Mode::Redundancy | Mode::UniqueCoverage
    )
}

/// Hover text for a menu command: what it does, then what it needs.
fn describe_requirements(description: &str, requirements: &[Requirement]) -> String {
    let mut text = description.to_string();
    text.push_str("\n\nRequires:");
    for requirement in requirements {
        text.push_str("\n  ");
        text.push(if requirement.met { '✔' } else { '✖' });
        text.push(' ');
        text.push_str(&requirement.text);
        if !requirement.required {
            text.push_str(" (optional)");
        }
    }
    text
}

impl Requirement {
    fn new(met: bool, text: String) -> Self {
        Self {
            met,
            required: true,
            text,
        }
    }

    fn optional(met: bool, text: String) -> Self {
        Self {
            met,
            required: false,
            text,
        }
    }

    fn blocking(&self) -> bool {
        self.required && !self.met
    }
}

fn incomplete_link_graph_reason(
    is_calculating: bool,
    links_superseded: bool,
    links_inputs: Option<&str>,
) -> Option<&'static str> {
    if is_calculating {
        Some("Wait for the link calculation to finish.")
    } else if links_superseded {
        Some("Link calculation was interrupted. Use Analysis → Recalculate → All Links.")
    } else if links_inputs.is_none() {
        Some("Calculate the current link graph using Analysis → Recalculate → All Links.")
    } else {
        None
    }
}

fn apply_route_swap(
    pair: (NodeId, NodeId),
    epoch: u64,
    route_swap: Option<(u64, (NodeId, NodeId))>,
) -> (NodeId, NodeId) {
    if route_swap == Some((epoch, pair)) {
        (pair.1, pair.0)
    } else {
        pair
    }
}

impl RidgeCastApp {
    /// Cheap fingerprint of the parts of the mesh an analysis depends on, used
    /// to mark a result stale when the network changes underneath it.
    pub(crate) fn analysis_fingerprint(&self) -> u64 {
        fingerprint_of(&self.mesh)
            .wrapping_add(self.network_document.epoch.rotate_left(11))
            .wrapping_add(self.network_document.revision.rotate_left(17))
            .wrapping_add(self.terrain_manager.terrain_data_version().rotate_left(23))
            .wrapping_add((self.land_cover_manager.data_revision() as u64).rotate_left(29))
            .wrapping_add((self.population_manager.data_revision() as u64).rotate_left(31))
            .wrapping_add(crate::engine::itm_dsm::data_revision().rotate_left(37))
    }

    /// Nodes the user has flagged as backbone. Most commands are meaningless
    /// without at least one.
    fn backbone_count(&self) -> usize {
        self.mesh.nodes().filter(|n| n.is_backbone).count()
    }

    pub(crate) fn analysis_link_graph_blocker(&self) -> Option<&'static str> {
        incomplete_link_graph_reason(
            self.is_calculating,
            self.links_superseded,
            self.mesh.links_inputs.as_deref(),
        )
    }

    fn analysis_route_selection(&self) -> Option<(NodeId, NodeId)> {
        crate::app::independent_paths::selected_pair(
            &self.selected_node_recency,
            &self.selected_nodes,
        )
    }

    fn analysis_route_pair(&self, pair: (NodeId, NodeId)) -> (NodeId, NodeId) {
        apply_route_swap(pair, self.network_document.epoch, self.analysis.route_swap)
    }

    fn analysis_route_direction_ui(&mut self, ui: &mut egui::Ui) {
        let Some(selection) = self.analysis_route_selection() else {
            return;
        };
        let (source, destination) = self.analysis_route_pair(selection);
        let label = |id| {
            self.mesh
                .get_node(id)
                .map_or_else(|| format!("Node {id}"), |node| node.active_name())
        };
        ui.label(format!("Source  {}", label(source)));
        ui.label(format!("Destination  {}", label(destination)));
        if ui
            .button("Swap direction")
            .on_hover_text("Use the destination as the source for the next route search. Radio links can work in only one direction.")
            .clicked()
        {
            self.analysis.route_swap = (selection == (source, destination))
                .then_some((self.network_document.epoch, selection));
        }
    }

    /// Every precondition a command has, satisfied or not.
    ///
    /// The list is complete rather than short-circuiting on the first failure:
    /// a menu item that reveals one missing thing at a time makes the user
    /// discover its requirements by trial and error. The tooltip shows all of
    /// them with their current state, so what is missing is visible at a glance.
    fn analysis_requirements(&self, kind: AnalysisKindUi) -> Vec<Requirement> {
        let mut requirements = Vec::new();

        let enabled_nodes = self.mesh.nodes().filter(|n| n.enabled).count();
        requirements.push(Requirement::new(
            enabled_nodes >= 2,
            format!("At least two enabled nodes ({enabled_nodes} present)"),
        ));

        let link_blocker = self.analysis_link_graph_blocker();
        let link_status = link_blocker.unwrap_or_else(|| {
            if self.mesh.links().next().is_none() {
                "Current link calculation complete with no viable links."
            } else {
                "Current link calculation complete."
            }
        });
        requirements.push(Requirement::new(
            link_blocker.is_none(),
            link_status.to_string(),
        ));

        // Reachability is measured against the intended roots, so without a
        // backbone there is nothing for "connected" to mean.
        if !kind.needs_pair() {
            let backbone = self.backbone_count();
            requirements.push(Requirement::new(
                backbone > 0,
                format!(
                    "At least one node marked Backbone Hub in its edit window \
                     ({backbone} marked)"
                ),
            ));
        }

        let selected = self.selected_nodes.len();
        if kind.needs_pair() {
            requirements.push(Requirement::new(
                selected == 2,
                format!("Exactly two nodes selected on the map, as source and destination ({selected} selected)"),
            ));
        } else if kind.needs_single_node() {
            requirements.push(Requirement::new(
                selected == 1,
                format!("Exactly one node selected on the map ({selected} selected)"),
            ));
        } else if kind == AnalysisKindUi::RankCandidates {
            requirements.push(Requirement::new(
                selected > 0,
                format!(
                    "One or more nodes selected to treat as candidate sites ({selected} selected)"
                ),
            ));
        }

        if kind.needs_coverage() {
            // Testing the cells directly would be a scan of the whole raster,
            // and this runs for every menu item on every frame the menu is open.
            // The merge mode is what decides whether the per-cell serving
            // breakdown was recorded at all, so ask that instead.
            let has_coverage = records_serving_nodes(self.effective_coverage_merge_mode())
                && !self.coverage_cache.is_empty()
                && !self.is_calculating_coverage;
            // Not a hard requirement: the analysis still runs and reports the
            // demand columns as unavailable, which is more useful than refusing.
            requirements.push(Requirement::optional(
                has_coverage,
                "Coverage calculated in Best Unit, Redundancy, or Unique Coverage mode, for the coverage and population columns"
                    .to_string(),
            ));
        }

        requirements
    }

    /// Why a command cannot run right now, if it cannot.
    fn analysis_blocker(&self, kind: AnalysisKindUi) -> Option<String> {
        self.analysis_requirements(kind)
            .into_iter()
            .find(|requirement| requirement.blocking())
            .map(|requirement| requirement.text)
    }

    /// Starts an analysis on a worker thread, cancelling any run already in flight.
    ///
    /// Persists the current parameters as the network's analysis profile (an undoable settings
    /// change). If a precondition is unmet, nothing runs and the reason is shown in the window.
    /// The worker sees only an immutable snapshot plus cloned settings, and every result field it
    /// will publish is staged as `pending_*` until `poll_analysis` receives `Done`.
    pub(crate) fn start_analysis(&mut self, ctx: &egui::Context, kind: AnalysisKindUi) {
        self.sync_analysis_profile();
        let profile = self.analysis.profile();
        if self.mesh.config.analysis_profile.as_ref() != Some(&profile) {
            let before = crate::app::NetworkSettings::capture(&self.mesh);
            self.mesh.config.analysis_profile = Some(profile.clone());
            self.analysis.restored_profile = Some(profile.clone());
            self.push_command(crate::app::NetworkCommand::SettingsChanged {
                before,
                after: crate::app::NetworkSettings::capture(&self.mesh),
            });
            self.save_network();
        }
        if let Some(reason) = self.analysis_blocker(kind) {
            self.analysis.error = Some(reason);
            self.analysis.show_window = true;
            return;
        }
        self.cancel_analysis();

        let fingerprint = self.analysis_fingerprint();
        let options = self.analysis.snapshot_options(fingerprint);
        // Pair/failure selections contain at most two IDs; candidate requests
        // have a domain limit of 512. No unbounded selection copy runs here.
        if kind == AnalysisKindUi::RankCandidates && self.selected_nodes.len() > 512 {
            self.analysis.error = Some("Select at most 512 candidate sites for one run.".into());
            self.analysis.show_window = true;
            return;
        }
        let selected = if kind.needs_pair() {
            self.analysis_route_selection()
                .map(|pair| self.analysis_route_pair(pair))
                .map_or_else(Vec::new, |(source, destination)| vec![source, destination])
        } else if kind.needs_single_node() || kind == AnalysisKindUi::RankCandidates {
            let mut selected = self.selected_nodes.iter().copied().collect::<Vec<_>>();
            selected.sort_unstable();
            selected
        } else {
            Vec::new()
        };

        let policy = self.analysis.policy();
        let direction = self.analysis.direction;
        let objective = self.analysis.objective;
        let disjoint_mode = self.analysis.disjoint_mode;
        let exact_contention = self.analysis.exact_contention;
        let articulation_only = self.analysis.sweep_articulation_only;
        let policy_text = self.analysis.describe_policy();
        let candidate_weights = self.analysis.candidate_weights;
        let candidate_project_pair = (
            self.analysis.candidate_route_source,
            self.analysis.candidate_route_destination,
        );
        let source_mesh = self.mesh.analysis_source_snapshot();
        let terrain = self.terrain_manager.clone();
        let propagation = self.propagation_settings.clone();
        let land_cover = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let facility_population = self.population_manager.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = CancellationToken::default();
        self.analysis.rx = Some(rx);
        self.analysis.cancel = Some(cancel.clone());
        self.analysis.running = Some(kind);
        self.analysis.progress = None;
        self.analysis.started_at = Some(Instant::now());
        self.analysis.error = None;
        self.analysis.pending_direction = direction;
        self.analysis.pending_fingerprint = fingerprint;
        self.analysis.pending_policy = policy_text.clone();
        self.analysis.pending_profile = Some(profile.clone());
        self.analysis.pending_propagation = Some(propagation.clone());
        self.analysis.pending_land_cover = Some(land_cover_config.clone());
        self.analysis.show_window = true;

        let ctx = ctx.clone();

        // Only the demand-weighted analyses read coverage. Sharing the cells is
        // an `Arc` clone; the pass over them — millions of cells on a large
        // coverage — happens on the worker, not here.
        // Not shared while coverage is still streaming. Holding the `Arc` would
        // make every remaining chunk append deep-copy the whole raster, since
        // that append goes through `Arc::make_mut` — and a half-built coverage
        // would give a misleading population figure anyway.
        let coverage_ready = !self.is_calculating_coverage && !self.coverage_cache.is_empty();
        let (coverage_cells, population_mgr) = if kind.needs_coverage() && coverage_ready {
            (
                Some(self.coverage_cache.clone()),
                Some(self.population_manager.clone()),
            )
        } else {
            (None, None)
        };

        std::thread::spawn(move || {
            let report_propagation = propagation.clone();
            let _settings = crate::engine::propagation::enter_settings_snapshot(propagation);
            let started = Instant::now();
            let (snapshot, mut warnings) =
                match build_snapshot_cancellable(&source_mesh, &options, &cancel) {
                    Ok(snapshot) => snapshot,
                    Err(_) => return,
                };
            let index_of = |id| {
                snapshot
                    .nodes
                    .iter()
                    .find(|node| node.project_id == id)
                    .map(|node| node.ix)
            };
            let selected_ix = selected
                .iter()
                .filter_map(|id| index_of(*id))
                .collect::<Vec<_>>();
            let invalid_selection = if kind.needs_pair() && selected_ix.len() != 2 {
                Some(
                    "The selected nodes are not both in the analysis set. Markers and disabled nodes are excluded.",
                )
            } else if kind == AnalysisKindUi::NodeFailure && selected_ix.len() != 1 {
                Some("The selected node is not in the analysis set.")
            } else {
                None
            };
            if let Some(error) = invalid_selection {
                let _ = tx.send(AnalysisMessage::Failed(error.into()));
                ctx.request_repaint();
                return;
            }
            let (source, destination) = match selected_ix.as_slice() {
                [a, b] => (*a, *b),
                [a] => (*a, *a),
                // Kinds that take no pair ignore these placeholders.
                _ => (0, 0),
            };
            let route_endpoints = kind.needs_pair().then(|| {
                let source = &snapshot.nodes[usize::from(source)];
                let destination = &snapshot.nodes[usize::from(destination)];
                RouteEndpoints {
                    source_id: source.project_id,
                    source_name: source.display_name.clone(),
                    destination_id: destination.project_id,
                    destination_name: destination.display_name.clone(),
                }
            });
            let candidate_pair = match candidate_project_pair {
                (Some(a), Some(b)) => index_of(a).zip(index_of(b)),
                _ => None,
            };
            let needs_facilities = matches!(
                kind,
                AnalysisKindUi::FacilityService
                    | AnalysisKindUi::PopulationService
                    | AnalysisKindUi::RankCandidates
            );
            let facility_mesh = if needs_facilities {
                let mut mesh = crate::graph::routing::MeshNetwork::new();
                mesh.systems = source_mesh.systems.clone();
                mesh.config = source_mesh.config.clone();
                mesh.frequency_mhz = source_mesh.frequency_mhz;
                for node in source_mesh.nodes() {
                    if cancel.is_canceled() {
                        return;
                    }
                    mesh.add_node(node.clone());
                }
                Some(mesh)
            } else {
                None
            };
            // Release the live graph before terrain/RF work or large analysis
            // passes, so later UI edits usually retain unique graph ownership.
            drop(source_mesh);
            if cancel.is_canceled() {
                return;
            }
            let facility_index = if let Some(facility_mesh) = &facility_mesh {
                crate::analysis::facilities::resolve_inventory(
                    facility_mesh,
                    &snapshot,
                    f64::from(policy.minimum_margin_db_tenths) / 10.0,
                    &cancel,
                    |site, receiver| {
                        let evaluation = crate::link_eval::evaluate_link_profile(
                            site,
                            receiver,
                            facility_mesh.frequency_mhz,
                            &terrain,
                            &land_cover,
                            &land_cover_config,
                        )
                        .ok_or_else(|| "terrain unavailable for facility RF path".to_string())?;
                        if evaluation.terrain_source_summary.contains("Fallback")
                            || evaluation.terrain_source_summary == "Unknown"
                        {
                            return Err("terrain is unavailable for the facility path".into());
                        }
                        let margin = |tx: &crate::graph::models::ResolvedNodeProfile,
                                      rx: &crate::graph::models::ResolvedNodeProfile,
                                      elevation: f64| {
                            let noise = crate::engine::ambient_noise::calculate_for_node(
                                rx,
                                facility_mesh.frequency_mhz,
                                &land_cover,
                                Some(&facility_population),
                                &facility_mesh.config.ambient_noise,
                                None,
                                0,
                            )
                            .complete_noise_floor_dbm()
                            .unwrap_or(f64::NAN);
                            let bearing =
                                crate::graph::models::bearing_deg(tx.lat, tx.lon, rx.lat, rx.lon);
                            let reverse =
                                crate::graph::models::bearing_deg(rx.lat, rx.lon, tx.lat, tx.lon);
                            tx.eirp_for_ray(bearing, elevation) - evaluation.path_loss_db
                                + rx.gain_for_ray_dbi(reverse, -elevation)
                                - rx.system_loss_db
                                - noise
                        };
                        let elevation = evaluation.geometric_ray_elevation_deg();
                        Ok((
                            margin(site, receiver, elevation),
                            margin(receiver, site, -elevation),
                        ))
                    },
                )
            } else {
                Ok(None)
            };
            let facility_index = match facility_index {
                Ok(index) => index,
                Err(error) => {
                    let _ = tx.send(AnalysisMessage::Failed(error.to_string()));
                    ctx.request_repaint();
                    return;
                }
            };

            // Built here rather than on the UI thread: this walks every coverage
            // cell, and on a large raster that is far too much work to do inside
            // a frame.
            let coverage_resolution_m = coverage_cells
                .as_ref()
                .and_then(|cells| crate::analysis::coverage::retained_hex_resolution_m(cells));
            let (coverage_index, cell_centers) = match coverage_cells {
                Some(cells) => {
                    let (index, centers) =
                        crate::analysis::coverage::build_coverage_index(&cells, &snapshot, &policy);
                    if !index.has_two_way_inputs() {
                        warnings.push(AnalysisWarning::CoverageDataUnavailable);
                        (None, None)
                    } else {
                        (
                            Some(std::sync::Arc::new(index)),
                            Some(std::sync::Arc::new(centers)),
                        )
                    }
                }
                None => (None, None),
            };

            let outcome = run_analysis(
                kind,
                &snapshot,
                &policy,
                RunParameters {
                    direction,
                    source,
                    destination,
                    objective,
                    disjoint_mode,
                    exact_contention,
                    articulation_only,
                    candidate_ids: selected,
                    candidate_weights,
                    candidate_pair,
                    coverage_resolution_m,
                },
                coverage_index,
                cell_centers,
                population_mgr,
                facility_index,
                &cancel,
                &tx,
                &ctx,
            );

            let message = match outcome {
                Ok((outcome, extra)) => {
                    warnings.extend(extra);
                    let names = snapshot
                        .nodes
                        .iter()
                        .map(|node| node.display_name.clone())
                        .collect::<Vec<_>>();
                    let csv = Self::analysis_csv_for(&outcome, &names);
                    let report_warnings =
                        warnings.iter().map(ToString::to_string).collect::<Vec<_>>();
                    let report = serde_json::json!({"analysis":kind.title(),"profile":profile,
                        "assumptions":policy_text,"propagation":report_propagation,
                        "land_cover":land_cover_config,"route_endpoints":&route_endpoints,
                        "warnings":report_warnings,"result_csv":csv});
                    let json = serde_json::to_string_pretty(&report).unwrap_or_default();
                    if cancel.is_canceled() {
                        return;
                    }
                    AnalysisMessage::Done {
                        outcome: Box::new(outcome),
                        names,
                        route_endpoints,
                        warnings,
                        duration_ms: started.elapsed().as_millis(),
                        csv: std::sync::Arc::new(csv),
                        json: std::sync::Arc::new(json),
                    }
                }
                Err(error) => AnalysisMessage::Failed(route_endpoints.as_ref().map_or_else(
                    || error.to_string(),
                    |endpoints| format!("{}. {error}", endpoints.label()),
                )),
            };
            let _ = tx.send(message);
            ctx.request_repaint();
        });
    }

    /// Signals the running worker to stop and detaches from it. The previous result stays on
    /// screen; any late message from the worker is dropped with the receiver.
    pub(crate) fn cancel_analysis(&mut self) {
        if let Some(cancel) = self.analysis.cancel.take() {
            cancel.cancel();
        }
        self.analysis.rx = None;
        self.analysis.running = None;
        self.analysis.progress = None;
    }

    /// Drains worker messages. Called once per frame from the update loop.
    ///
    /// Also cancels a running analysis whose network, propagation or land-cover inputs changed
    /// since it started, and applies or rejects finished authored-input imports.
    pub(crate) fn poll_analysis(&mut self) {
        self.sync_analysis_profile();
        if let Some(rx) = &self.analysis.clipboard_rx
            && let Ok(result) = rx.try_recv()
        {
            self.analysis.clipboard_rx = None;
            if let Err(error) = result {
                self.analysis.error = Some(error);
            }
        }
        if self.analysis.running.is_some()
            && (self.analysis_link_graph_blocker().is_some()
                || self.analysis.pending_fingerprint != self.analysis_fingerprint()
                || self.analysis.pending_propagation.as_ref() != Some(&self.propagation_settings)
                || self.analysis.pending_land_cover.as_ref() != Some(&self.land_cover_config))
        {
            self.cancel_analysis();
            self.analysis.error = Some("Network inputs changed; run the analysis again.".into());
        }
        if let Some(rx) = &self.analysis.input_import_rx
            && let Ok((epoch, revision, result)) = rx.try_recv()
        {
            let canceled = self
                .analysis
                .input_import_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_canceled);
            self.analysis.input_import_rx = None;
            self.analysis.input_import_cancel = None;
            if canceled {
                self.analysis.error = Some("Authored input operation canceled.".into());
            } else if epoch != self.network_document.epoch
                || revision != self.network_document.revision
            {
                self.analysis.error =
                    Some("The network changed during input import; apply the inputs again.".into());
            } else {
                match result {
                    Err(error) => self.analysis.error = Some(error),
                    Ok(AuthoredInputsReply::Editor { links, facilities }) => {
                        self.analysis.link_inputs_json = links;
                        self.analysis.facility_inputs_json = facilities;
                        self.analysis.editing_inputs = true;
                    }
                    Ok(AuthoredInputsReply::Applied { links, facilities }) => {
                        let before = crate::app::NetworkSettings::capture(&self.mesh);
                        self.mesh.config.directed_link_assumptions = links;
                        self.mesh.config.facilities = facilities;
                        let after = crate::app::NetworkSettings::capture(&self.mesh);
                        self.push_command(crate::app::NetworkCommand::SettingsChanged {
                            before,
                            after,
                        });
                        self.cancel_analysis();
                        self.save_network();
                        self.analysis.editing_inputs = false;
                    }
                }
            }
        }
        let Some(rx) = self.analysis.rx.as_ref() else {
            return;
        };
        let mut finished = false;
        while let Ok(message) = rx.try_recv() {
            match message {
                AnalysisMessage::Progress {
                    phase,
                    completed,
                    total,
                } => {
                    self.analysis.progress = Some((phase, completed, total));
                }
                AnalysisMessage::Done {
                    outcome,
                    names,
                    route_endpoints,
                    warnings,
                    duration_ms,
                    csv,
                    json,
                } => {
                    self.analysis.outcome = Some(*outcome);
                    self.analysis.outcome_kind = self.analysis.running;
                    self.analysis.outcome_names = names;
                    self.analysis.outcome_route_endpoints = route_endpoints;
                    self.analysis.outcome_direction = self.analysis.pending_direction;
                    self.analysis.outcome_profile = self.analysis.pending_profile.take();
                    self.analysis.outcome_propagation = self.analysis.pending_propagation.take();
                    self.analysis.outcome_land_cover = self.analysis.pending_land_cover.take();
                    self.analysis.outcome_fingerprint = self.analysis.pending_fingerprint;
                    self.analysis.outcome_policy =
                        std::mem::take(&mut self.analysis.pending_policy);
                    self.analysis.outcome_duration_ms = duration_ms;
                    self.analysis.outcome_csv = csv;
                    self.analysis.outcome_json = json;
                    self.analysis.warnings = warnings;
                    self.analysis.error = None;
                    finished = true;
                }
                AnalysisMessage::Failed(error) => {
                    self.analysis.error = Some(error);
                    finished = true;
                }
            }
        }
        if finished {
            self.analysis.rx = None;
            self.analysis.cancel = None;
            self.analysis.running = None;
            self.analysis.progress = None;
        }
    }
}

impl RidgeCastApp {
    /// Copies to the system clipboard on a short-lived thread (clipboard access can block);
    /// ignored while a previous copy is pending. A failure surfaces via `poll_analysis`.
    fn copy_analysis_text(&mut self, text: std::sync::Arc<String>, context: &egui::Context) {
        if self.analysis.clipboard_rx.is_some() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        self.analysis.clipboard_rx = Some(receiver);
        let context = context.clone();
        std::thread::spawn(move || {
            let result = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(text.as_ref().clone()))
                .map_err(|error| format!("Could not copy analysis report: {error}"));
            let _ = sender.send(result);
            context.request_repaint();
        });
    }

    /// Reloads the window's parameters when the mesh's saved analysis profile changed behind it
    /// (e.g. undo/redo or loading a network), cancelling any run. An invalid saved profile is
    /// reported and leaves the current parameters alone.
    fn sync_analysis_profile(&mut self) {
        if self.analysis.restored_profile == self.mesh.config.analysis_profile {
            return;
        }
        self.cancel_analysis();
        let saved = self.mesh.config.analysis_profile.clone();
        let profile = saved.clone().unwrap_or_else(|| AnalysisProfile {
            phy_rate_bps: Some(default_phy_rate_kbps() * 1000.0),
            ..Default::default()
        });
        if let Err(error) = profile.validate() {
            self.analysis.error = Some(error);
            return;
        }
        self.analysis.minimum_margin_db = profile.minimum_margin_db;
        self.analysis.direction = profile.direction;
        self.analysis.objective = profile.objective;
        self.analysis.disjoint_mode = profile.disjoint_mode;
        self.analysis.phy_rate_kbps = profile.phy_rate_bps.unwrap_or(0.0) / 1000.0;
        self.analysis.latency_ms_per_hop = profile.latency_ms_per_hop;
        self.analysis.exact_contention = profile.exact_contention;
        self.analysis.sweep_articulation_only = profile.sweep_articulation_only;
        self.analysis.profile_name = profile.name;
        self.analysis.candidate_weights = profile.candidate_weights;
        self.analysis.restored_profile = saved;
    }
}

/// Per-run inputs for `run_analysis`, already translated from project node IDs to snapshot
/// indices where the analysis needs them.
struct RunParameters {
    coverage_resolution_m: Option<f64>,
    candidate_weights: CandidateWeights,
    candidate_pair: Option<(NodeIx, NodeIx)>,
    direction: ServiceDirection,
    source: NodeIx,
    destination: NodeIx,
    objective: RouteObjective,
    disjoint_mode: DisjointMode,
    exact_contention: bool,
    articulation_only: bool,
    /// Project IDs the user selected to evaluate as candidate sites.
    candidate_ids: Vec<crate::graph::models::NodeId>,
}

type RunResult = Result<(AnalysisOutcome, Vec<AnalysisWarning>), AnalysisError>;

/// Backbone service before and after one node fails, plus the nodes stranded
/// purely by that failure.
fn failure_scenario(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    backbone: &[NodeIx],
    direction: ServiceDirection,
    failed: NodeIx,
) -> (
    crate::analysis::sweep::ServiceState,
    crate::analysis::sweep::ServiceState,
    Vec<NodeIx>,
) {
    let node_count = snapshot.nodes.len();
    let disabled: Vec<bool> = (0..node_count)
        .map(|i| !snapshot.nodes[i].enabled)
        .collect();
    let baseline = backbone_service_state(snapshot, policy, &disabled, backbone, direction);

    let mut excluded = disabled;
    excluded[usize::from(failed)] = true;
    let after = backbone_service_state(snapshot, policy, &excluded, backbone, direction);

    let stranded: Vec<NodeIx> = (0..node_count)
        .filter(|&i| i != usize::from(failed) && baseline.connected[i] && !after.connected[i])
        .map(|i| i as NodeIx)
        .collect();
    (baseline, after, stranded)
}

/// Runs one analysis to completion on the worker thread, passing `cancel` to the long-running
/// routines and sending `Progress` over `tx` where a sweep reports it. Returns the outcome plus
/// any warnings it raised itself; a failure to find a route is an `InvalidInput` error.
#[allow(clippy::too_many_arguments, clippy::collapsible_if)]
fn run_analysis(
    kind: AnalysisKindUi,
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    parameters: RunParameters,
    coverage_index: Option<std::sync::Arc<crate::analysis::coverage::CoverageIndex>>,
    cell_centers: Option<std::sync::Arc<Vec<(f64, f64)>>>,
    population_mgr: Option<std::sync::Arc<crate::engine::population::PopulationManager>>,
    facility_index: Option<FacilityIndex>,
    cancel: &CancellationToken,
    tx: &Sender<AnalysisMessage>,
    ctx: &egui::Context,
) -> RunResult {
    let failure_options = FailureOptions {
        backbone: Vec::new(),
        direction: parameters.direction,
    };

    match kind {
        AnalysisKindUi::BackboneConnectivity => {
            resolve_backbone(snapshot, &failure_options)?;
            let result = analyze_backbone_connectivity(snapshot, policy, None);
            Ok((
                AnalysisOutcome::Connectivity(Box::new(ConnectivityDisplay::prepare(result))),
                Vec::new(),
            ))
        }
        AnalysisKindUi::CriticalNodes => {
            resolve_backbone(snapshot, &failure_options)?;
            let result = analyze_articulation_points(snapshot, policy, false);
            Ok((AnalysisOutcome::Critical(Box::new(result)), Vec::new()))
        }
        AnalysisKindUi::NMinusOneSweep => {
            let scope = if parameters.articulation_only {
                SweepScope::ArticulationPointsOnly
            } else {
                SweepScope::AllNodes
            };
            // Repainting on every scenario would cost more than the scenario
            // does, so progress is throttled to roughly ten updates a second.
            let last_sent = std::sync::Mutex::new(Instant::now());
            let total = snapshot.nodes.len() as u64;
            let report = |completed: u64| {
                let mut last = last_sent.lock().expect("progress clock is never poisoned");
                if last.elapsed().as_millis() >= 100 {
                    *last = Instant::now();
                    let _ = tx.send(AnalysisMessage::Progress {
                        phase: "Failing nodes",
                        completed,
                        total: Some(total),
                    });
                    ctx.request_repaint();
                }
            };
            let result = n_minus_one_sweep(
                snapshot,
                policy,
                &failure_options,
                &scope,
                coverage_index.as_deref(),
                cell_centers.as_deref().map(|v| v.as_slice()),
                population_mgr.as_deref(),
                cancel,
                &report,
            )?;
            let warnings = result.warnings.clone();
            // Immutable view metadata is prepared on this existing worker;
            // rendering only indexes the requested, bounded page.
            let display = SweepDisplay::prepare(result);
            Ok((AnalysisOutcome::Sweep(Box::new(display)), warnings))
        }
        AnalysisKindUi::BestRoute | AnalysisKindUi::Throughput => {
            let request = RouteRequest {
                source: parameters.source,
                destination: parameters.destination,
                policy: policy.clone(),
                objective: parameters.objective,
                minimum_margin_db_tenths: None,
                avoid_nodes: Vec::new(),
                avoid_risk_groups: Vec::new(),
            };
            let route = find_best_route(snapshot, &request).ok_or_else(|| {
                AnalysisError::InvalidInput(
                    "No route exists between those nodes under the current link policy."
                        .to_string(),
                )
            })?;
            let weakest = analyze_weakest_link(snapshot, &route.edges);
            let throughput = estimate_route_throughput(
                snapshot,
                &route.edges,
                &ThroughputRequest {
                    model: ThroughputModel::InterferenceAware,
                    packet: PacketProfile::default(),
                    exact_contention: parameters.exact_contention,
                    ..ThroughputRequest::default()
                },
                cancel,
            );
            let warnings = throughput.warnings.clone();
            Ok((
                AnalysisOutcome::Route(Box::new(RouteOutcome {
                    route,
                    weakest,
                    throughput,
                })),
                warnings,
            ))
        }
        AnalysisKindUi::BestPaths => {
            let request = RouteRequest {
                source: parameters.source,
                destination: parameters.destination,
                policy: policy.clone(),
                objective: parameters.objective,
                minimum_margin_db_tenths: None,
                avoid_nodes: Vec::new(),
                avoid_risk_groups: Vec::new(),
            };
            let routes = find_best_routes_cancellable(snapshot, &request, 5, cancel);
            if routes.is_empty() {
                return Err(AnalysisError::InvalidInput(
                    "No route exists between those nodes under the current link policy."
                        .to_string(),
                ));
            }
            Ok((AnalysisOutcome::Routes(routes), Vec::new()))
        }
        AnalysisKindUi::IndependentRoutes => {
            let request = IndependentRouteRequest::new(
                parameters.source,
                parameters.destination,
                parameters.disjoint_mode,
            );
            let result = independent_routes(snapshot, policy, &request, cancel)?;
            let warnings = result.warnings.clone();
            Ok((AnalysisOutcome::Independent(Box::new(result)), warnings))
        }
        AnalysisKindUi::NodeFailure => {
            let backbone = resolve_backbone(snapshot, &failure_options)?;
            let node_count = snapshot.nodes.len();
            let disabled: Vec<bool> = (0..node_count)
                .map(|i| !snapshot.nodes[i].enabled)
                .collect();
            let adjacency = mutual_neighbors(snapshot, policy);

            let baseline = backbone_service_state(
                snapshot,
                policy,
                &disabled,
                &backbone,
                parameters.direction,
            );
            let mut excluded = disabled.clone();
            excluded[usize::from(parameters.source)] = true;
            let after = backbone_service_state(
                snapshot,
                policy,
                &excluded,
                &backbone,
                parameters.direction,
            );

            let newly_disconnected: Vec<NodeIx> = (0..node_count)
                .filter(|&i| {
                    i != usize::from(parameters.source)
                        && baseline.connected[i]
                        && !after.connected[i]
                })
                .map(|i| i as NodeIx)
                .collect();
            let (components_before, _) = component_sizes_excluding(&adjacency, &disabled);
            let (components_after, largest_after) =
                component_sizes_excluding(&adjacency, &excluded);

            Ok((
                AnalysisOutcome::Failure(Box::new(FailureOutcome {
                    failed_node: parameters.source,
                    newly_disconnected,
                    baseline_connected: baseline.connected_count,
                    surviving_connected: after.connected_count,
                    components_before,
                    components_after,
                    largest_component_after: largest_after,
                    backbone_remaining: backbone
                        .iter()
                        .filter(|&&ix| ix != parameters.source)
                        .count(),
                })),
                Vec::new(),
            ))
        }
        AnalysisKindUi::PopulationService | AnalysisKindUi::FacilityService => {
            let backbone = resolve_backbone(snapshot, &failure_options)?;
            let (baseline, after, stranded) = failure_scenario(
                snapshot,
                policy,
                &backbone,
                parameters.direction,
                parameters.source,
            );

            let impact = crate::analysis::service::calculate_failure_impact(
                parameters.source,
                stranded,
                &crate::analysis::service::ServiceInputs {
                    facilities: facility_index.as_ref(),
                    scenario: crate::analysis::service::ServiceScenario {
                        baseline_connected: &baseline.connected,
                        surviving_connected: &after.connected,
                    },
                    coverage_index: coverage_index.as_deref(),
                    cell_centers: cell_centers.as_deref().map(|v| v.as_slice()),
                    population: population_mgr.as_deref(),
                    // One scenario, so the per-cell serving count is affordable.
                    include_redundancy: true,
                },
            );
            let warnings = impact.warnings.clone();
            Ok((AnalysisOutcome::Service(Box::new(impact)), warnings))
        }
        AnalysisKindUi::RankCandidates => {
            // Fails early, with the same message as the other analyses, when there is no backbone hub.
            resolve_backbone(snapshot, &failure_options)?;
            let result = crate::analysis::candidates::rank_candidates_with_options(
                snapshot,
                &parameters.candidate_ids,
                crate::analysis::candidates::CandidateInputs {
                    coverage: coverage_index.as_deref(),
                    cell_centers: cell_centers.as_deref().map(|v| v.as_slice()),
                    population: population_mgr.as_deref(),
                    hex_resolution_m: parameters.coverage_resolution_m,
                    facilities: facility_index.as_ref(),
                },
                &crate::analysis::candidates::CandidateOptions {
                    policy: policy.clone(),
                    direction: parameters.direction,
                    route_pair: parameters.candidate_pair,
                    weights: parameters.candidate_weights,
                },
                cancel,
            )?;
            let warnings = result
                .first()
                .map(|first| first.warnings.clone())
                .unwrap_or_default();
            Ok((AnalysisOutcome::Candidates(result), warnings))
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Formats bits per second with an adaptive unit; `None` (rate unknown) reads "Not available".
fn format_bps(value: Option<f64>) -> String {
    match value {
        Some(bps) if bps >= 1_000_000.0 => format!("{:.2} Mbit/s", bps / 1_000_000.0),
        Some(bps) if bps >= 1_000.0 => format!("{:.1} kbit/s", bps / 1_000.0),
        Some(bps) => format!("{bps:.0} bit/s"),
        None => "Not available".to_string(),
    }
}

impl RidgeCastApp {
    /// Opens the Best 5 Routes dialog. That command only supports the fewest-hops and
    /// highest-reliability objectives, so any other stored objective is reset to fewest hops.
    pub(crate) fn open_best_paths_dialog(&mut self) {
        if !matches!(
            self.analysis.objective,
            RouteObjective::FewestHops | RouteObjective::HighestReliability
        ) {
            self.analysis.objective = RouteObjective::FewestHops;
        }
        self.analysis.show_best_paths_dialog = true;
    }

    pub(crate) fn show_best_paths_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.analysis.show_best_paths_dialog {
            return;
        }

        let ctx = ui.ctx().clone();
        let mut open = true;
        let mut run = false;
        let blocker = self.analysis_blocker(AnalysisKindUi::BestPaths);
        window_layout::fit_to_contents(
            egui::Window::new("Find Best 5 Routes")
                .default_width(440.0)
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.label("Find up to five distinct routes between the two selected nodes.");
                    self.analysis_route_direction_ui(ui);
                    ui.add_space(6.0);
                    ui.label("Optimize for:");
                    ui.radio_value(
                        &mut self.analysis.objective,
                        RouteObjective::FewestHops,
                        "Fewer links",
                    )
                    .on_hover_text(
                        "Rank routes by hop count, with stable node-order tie breaking.",
                    );
                    ui.radio_value(
                    &mut self.analysis.objective,
                    RouteObjective::HighestReliability,
                    "Most reliable",
                )
                .on_hover_text(
                    "Rank routes by the product of their predicted per-link success probabilities.",
                );
                },
                |ui| {
                    ui.add_space(8.0);
                    let response = ui
                        .add_enabled(blocker.is_none(), egui::Button::new("Find Paths"))
                        .on_hover_text(
                            "Run route analysis on a background worker and show up to five routes.",
                        );
                    if response.clicked() {
                        run = true;
                    }
                    if let Some(reason) = blocker.as_ref() {
                        response.on_disabled_hover_text(reason);
                        ui.weak(reason);
                    }
                },
            )
        });

        if run {
            self.analysis.show_best_paths_dialog = false;
            self.start_analysis(&ctx, AnalysisKindUi::BestPaths);
        } else if !open {
            self.analysis.show_best_paths_dialog = false;
        }
    }

    /// Draws the Analysis Results window: parameters, run status, then the last result. The
    /// result is rendered from data captured when the run finished and flagged stale if the
    /// network, propagation or land-cover settings have changed since.
    pub(crate) fn show_analysis_window(&mut self, ui: &mut egui::Ui) {
        if !self.analysis.show_window {
            return;
        }
        let mut open = true;
        let mut rerun: Option<AnalysisKindUi> = None;
        let mut cancel_requested = false;
        let ctx = ui.ctx().clone();

        window_layout::fit_to_contents(
            egui::Window::new("Analysis Results")
                .open(&mut open)
                .default_width(560.0)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Analysis);
                    ui.menu_button("Run an analysis", |ui| self.show_analysis_calculations(ui, false))
                        .response
                        .on_hover_text("Choose a network health, routing, service, or planning calculation. Each command's help shows what you need to run it.");
                });
                self.analysis_parameters_ui(ui);
                ui.separator();

                if let Some(kind) = self.analysis.running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Running {}…", kind.title()));
                        if ui
                            .button("Cancel")
                            .on_hover_text("Cancel the currently running network analysis job")
                            .clicked()
                        {
                            cancel_requested = true;
                        }
                    });
                    if let Some((phase, completed, total)) = self.analysis.progress {
                        let fraction = total
                            .filter(|&t| t > 0)
                            .map(|t| completed as f32 / t as f32)
                            .unwrap_or(0.0);
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .text(match total {
                                    Some(t) => format!("{phase}: {completed} / {t}"),
                                    None => phase.to_string(),
                                })
                                .animate(total.is_none()),
                        );
                    }
                    ctx.request_repaint();
                    ui.separator();
                }

                if let Some(error) = self.analysis.error.clone() {
                    ui.colored_label(egui::Color32::from_rgb(220, 90, 60), error);
                    ui.separator();
                }

                let Some(kind) = self.analysis.outcome_kind else {
                    if self.analysis.running.is_none() {
                        ui.label("Choose a calculation from Run an analysis to prepare a table.");
                    }
                    return;
                };

                ui.horizontal(|ui| {
                    ui.heading(kind.title());
                    if self.analysis.outcome_fingerprint != self.analysis_fingerprint()
                        || self.analysis.outcome_propagation.as_ref() != Some(&self.propagation_settings)
                        || self.analysis.outcome_land_cover.as_ref() != Some(&self.land_cover_config)
                    {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 160, 60),
                            "⚠ stale — the network changed since this ran",
                        );
                    }
                });
                // The assumptions are part of the result. A connectivity answer
                // means nothing without the link policy that produced it.
                ui.label(
                    egui::RichText::new(format!(
                        "{}  ·  {} ms",
                        self.analysis.outcome_policy, self.analysis.outcome_duration_ms
                    ))
                    .weak(),
                );
                if let Some(pair) = &self.analysis.outcome_route_endpoints {
                    ui.label(pair.label());
                }
                if kind.needs_pair() {
                    ui.collapsing("Direction for next run", |ui| {
                        self.analysis_route_direction_ui(ui);
                    })
                    .header_response
                    .on_hover_text("Review or reverse the selected endpoints before running the route analysis again.");
                }

                ui.horizontal(|ui| {
                    if ui
                        .button("Re-run")
                        .on_hover_text(
                            "Re-run the current analysis using updated network state and settings",
                        )
                        .clicked()
                    {
                        rerun = Some(kind);
                    }
                    if ui
                        .add_enabled(self.analysis.clipboard_rx.is_none(), egui::Button::new("Copy as CSV"))
                        .on_hover_text(
                            "Copy the results table as CSV so you can paste it into a spreadsheet.",
                        )
                        .clicked()
                    {
                        self.copy_analysis_text(self.analysis.outcome_csv.clone(), ui.ctx());
                    }
                    if ui
                        .button("Clear")
                        .on_hover_text("Clear current analysis results from the window")
                        .clicked()
                    {
                        self.analysis.outcome = None;
                        self.analysis.outcome_kind = None;
                        self.analysis.outcome_route_endpoints = None;
                        self.analysis.warnings.clear();
                    }
                    if ui.add_enabled(self.analysis.clipboard_rx.is_none(), egui::Button::new("Copy report JSON")).on_hover_text("Copy the full report and the settings used for this run as JSON text. Paste it into a file or another tool that reads JSON.").clicked() {
                        self.copy_analysis_text(self.analysis.outcome_json.clone(), ui.ctx());
                    }
                    if self.analysis.clipboard_rx.is_some() { ui.spinner(); }
                });

                if !self.analysis.warnings.is_empty() {
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new(format!(
                        "⚠ {} assumption(s) and warning(s)",
                        self.analysis.warnings.len()
                    ))
                    .default_open(true)
                    .show(ui, |ui| {
                        for warning in &self.analysis.warnings {
                            ui.label(format!("• {warning}"));
                        }
                    })
                    .header_response
                    .on_hover_text("View analysis warnings, missing data assumptions, and estimation caveats.");
                }

                ui.separator();
                egui::ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| self.analysis_result_ui(ui));
            });
        });

        if cancel_requested {
            self.cancel_analysis();
        }
        if let Some(kind) = rerun {
            self.start_analysis(&ctx, kind);
        }
        if !open {
            self.analysis.show_window = false;
        }
    }

    /// The collapsible Assumptions section. Any change to the profile is stored on the mesh as one
    /// undoable settings change, saved, and cancels a running analysis, since its result would no
    /// longer match the assumptions shown. Authored-input editing and import run on worker
    /// threads (including the native file picker) so they never block the UI.
    fn analysis_parameters_ui(&mut self, ui: &mut egui::Ui) {
        self.sync_analysis_profile();
        let before_profile = self.analysis.profile();
        let before = crate::app::NetworkSettings::capture(&self.mesh);
        egui::CollapsingHeader::new("Assumptions")
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Saved profile name:");
                    ui.text_edit_singleline(&mut self.analysis.profile_name).on_hover_text("Saved with this network; result assumptions identify this profile.");
                });
                let mut latency_known=self.analysis.latency_ms_per_hop.is_some();
                if ui.checkbox(&mut latency_known,"Explicit uniform delay (ms/hop)").on_hover_text("Unknown delay disables latency routing on hops without overrides. Positive uniform delay chooses fewest hops; zero ties all paths.").changed() {
                    self.analysis.latency_ms_per_hop=latency_known.then_some(1.0);
                }
                if let Some(delay)=&mut self.analysis.latency_ms_per_hop {
                    ui.add(crate::app::ui::drag_value(delay).range(0.0..=1_000_000.0).suffix(" ms/hop")).on_hover_text("Authored delay assumption, without queueing or MAC prediction. Directed measured/assumed values override this fallback.");
                }
                ui.add(
                    crate::app::ui::slider(&mut self.analysis.minimum_margin_db, -10.0..=40.0)
                        .step_by(0.5)
                        .text("Minimum link margin (dB)"),
                )
                .on_hover_text(
                    "Links below this fade margin are treated as unusable by every analysis.",
                );

                ui.horizontal(|ui| {
                    ui.label("Service requires:");
                    for (value, label, tooltip) in [
                        (
                            ServiceDirection::TwoWay,
                            "Two-way",
                            "Require paths in both uplink and downlink directions between site and backbone.",
                        ),
                        (
                            ServiceDirection::Downlink,
                            "Downlink",
                            "Require paths from backbone hub to remote site (downlink only).",
                        ),
                        (
                            ServiceDirection::Uplink,
                            "Uplink",
                            "Require paths from remote site to backbone hub (uplink only).",
                        ),
                    ] {
                        ui.selectable_value(&mut self.analysis.direction, value, label)
                            .on_hover_text(tooltip);
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Assumed PHY rate:").on_hover_text(
                        "RidgeCast predicts a fade margin, not a modulation rate, so every \
                             throughput figure rests on this assumption and says so. Set it to \
                             zero to have throughput report Not available instead.",
                    );
                    ui.add(
                        crate::app::ui::drag_value(&mut self.analysis.phy_rate_kbps)
                            .speed(0.05)
                            .range(0.0..=1000.0)
                            .max_decimals(2)
                            .suffix(" kbit/s"),
                    )
                    .on_hover_text("Assumed physical layer data rate for throughput estimation. Set to zero to disable throughput reporting.");
                    egui::ComboBox::from_id_salt("phy_rate_preset")
                        .selected_text("Presets")
                        .show_ui(ui, |ui| {
                            for preset in phy_rate_presets() {
                                let label = if preset.kbit_per_second > 0.0 {
                                    format!(
                                        "{} — {:.2} kbit/s",
                                        preset.label, preset.kbit_per_second
                                    )
                                } else {
                                    preset.label.to_string()
                                };
                                if ui
                                    .selectable_label(false, label)
                                    .on_hover_text(&preset.detail)
                                    .clicked()
                                    {
                                        self.analysis.phy_rate_kbps = preset.kbit_per_second;
                                        ui.close();
                                    }
                            }
                        })
                        .response
                        .on_hover_text("Choose a documented radio PHY rate assumption; directed overrides take precedence.");
                });

                ui.horizontal(|ui| {
                    ui.label("Route objective:");
                    if self.analysis.running == Some(AnalysisKindUi::BestPaths)
                        || self.analysis.outcome_kind == Some(AnalysisKindUi::BestPaths)
                    {
                        for (value, label, tooltip) in [
                            (
                                RouteObjective::FewestHops,
                                "Fewest hops",
                                "Minimize the number of intermediate hops along the path.",
                            ),
                            (
                                RouteObjective::HighestReliability,
                                "Most reliable",
                                "Maximize end-to-end path reliability (product of link availabilities).",
                            ),
                        ] {
                            ui.selectable_value(&mut self.analysis.objective, value, label)
                                .on_hover_text(tooltip);
                        }
                    } else {
                        for (value, label, tooltip) in [
                            (
                                RouteObjective::FewestHops,
                                "Fewest hops",
                                "Minimize the number of intermediate hops along the path.",
                            ),
                            (
                                RouteObjective::HighestBottleneckMargin,
                                "Best margin",
                                "Maximize the worst (bottleneck) link fade margin along the route.",
                            ),
                            (
                                RouteObjective::HighestReliability,
                                "Most reliable",
                                "Maximize end-to-end path reliability (product of link availabilities).",
                            ),
                            (
                                RouteObjective::LowestLatency,
                                "Lowest latency",
                                "Minimize cumulative path latency (requires explicit delay inputs or hop delay).",
                            ),
                        ] {
                            ui.selectable_value(&mut self.analysis.objective, value, label)
                                .on_hover_text(tooltip);
                        }
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Independence:");
                    for (value, label, tooltip) in [
                        (
                            DisjointMode::Node,
                            "Node-disjoint",
                            "Paths share no intermediate nodes (strongest topological independence; implies edge-disjoint).",
                        ),
                        (
                            DisjointMode::Edge,
                            "Edge-disjoint",
                            "Paths share no links, but may pass through common intermediate nodes.",
                        ),
                        (
                            DisjointMode::Risk,
                            "Risk-disjoint",
                            "Paths share no common risk groups (e.g. shared towers, power grids, or common causes of failure).",
                        ),
                    ] {
                        ui.selectable_value(&mut self.analysis.disjoint_mode, value, label)
                            .on_hover_text(tooltip);
                    }
                });

                ui.checkbox(
                    &mut self.analysis.sweep_articulation_only,
                    "N-1 sweep: articulation points and backbone only",
                )
                .on_hover_text("Test only backbone sites and sites whose loss can split the network. This runs faster than testing every site.");
                ui.checkbox(
                    &mut self.analysis.exact_contention,
                    "Throughput: exact contention mode",
                )
                .on_hover_text(
                    "Use a more detailed check of which links compete for airtime. RidgeCast uses the standard estimate if the hop or time limit is reached.",
                );
                ui.separator();
                ui.label("Candidate scores: equal weights across available dimensions by default.");
                for (name,value) in [("Coverage",&mut self.analysis.candidate_weights.coverage),("Population",&mut self.analysis.candidate_weights.population),
                    ("Resilience",&mut self.analysis.candidate_weights.resilience),("Independent routes",&mut self.analysis.candidate_weights.routes),("Facilities",&mut self.analysis.candidate_weights.facilities)] {
                    ui.horizontal(|ui| {ui.label(name);ui.add(crate::app::ui::drag_value(value).range(0.0..=100.0).speed(0.1)).on_hover_text("Weight for this normalized, measured dimension. Zero excludes it from the composite.");});
                }
                for (key,label,value) in [("candidate_source","Route gain source",&mut self.analysis.candidate_route_source),("candidate_destination","Route gain destination",&mut self.analysis.candidate_route_destination)] {
                    egui::ComboBox::from_id_salt(key).selected_text(format!("{label}: {}",value.map(|id|id.to_string()).unwrap_or_else(||"None".into())))
                        .show_ui(ui,|ui| {
                            ui.selectable_value(value,None,"None").on_hover_text("Omit the independent-route score dimension.");
                            for node in self.mesh.nodes().filter(|node|node.enabled&&node.node_type!=crate::graph::models::NodeType::Marker) {
                                ui.selectable_value(value,Some(node.id),node.active_name()).on_hover_text("Fixed noncandidate endpoint for exact node-disjoint route gain.");
                            }
                        }).response.on_hover_text("Route gain is evaluated for this fixed pair when candidates are added one at a time.");
                }
                if ui
                    .add_enabled(
                        self.analysis.input_import_rx.is_none(),
                        egui::Button::new("Edit directed inputs and facility inventory"),
                    )
                    .on_hover_text("Edit JSON for individual link directions and locations whose service you track.")
                    .clicked()
                {
                    let epoch = self.network_document.epoch;
                    let revision = self.network_document.revision;
                    let links = self.mesh.config.directed_link_assumptions.clone();
                    let facilities = self.mesh.config.facilities.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.analysis.input_import_rx = Some(rx);
                    let cancel = CancellationToken::new();
                    self.analysis.input_import_cancel = Some(cancel.clone());
                    let context = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = (|| {
                            cancel.check().map_err(|error| error.to_string())?;
                            let links = serde_json::to_string_pretty(&links)
                                .map_err(|error| error.to_string())?;
                            cancel.check().map_err(|error| error.to_string())?;
                            let facilities = serde_json::to_string_pretty(&facilities)
                                .map_err(|error| error.to_string())?;
                            cancel.check().map_err(|error| error.to_string())?;
                            if links.len() > MAX_ANALYSIS_JSON_BYTES
                                || facilities.len() > MAX_ANALYSIS_JSON_BYTES
                            {
                                return Err(format!(
                                    "Analysis editor text exceeds {} MiB; edit bounded inputs through MCP instead.",
                                    MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                ));
                            }
                            Ok(AuthoredInputsReply::Editor {
                                links: links.into(),
                                facilities: facilities.into(),
                            })
                        })();
                        let _ = tx.send((epoch, revision, result));
                        context.request_repaint();
                    });
                }
                if ui
                    .add_enabled(
                        self.analysis.input_import_rx.is_none(),
                        egui::Button::new("Import facility JSON file…"),
                    )
                    .on_hover_text("Replace the facility inventory with a JSON file. You can undo the import.")
                    .clicked()
                {
                    let epoch = self.network_document.epoch;
                    let revision = self.network_document.revision;
                    let links = self.mesh.config.directed_link_assumptions.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.analysis.input_import_rx = Some(rx);
                    let cancel = CancellationToken::new();
                    self.analysis.input_import_cancel = Some(cancel.clone());
                    let context = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = (|| {
                            cancel.check().map_err(|error| error.to_string())?;
                            let path = rfd::FileDialog::new()
                                .add_filter("Facility JSON", &["json"])
                                .pick_file()
                                .ok_or("Facility import canceled.")?;
                            cancel.check().map_err(|error| error.to_string())?;
                            use std::io::Read;
                            let mut text = String::new();
                            std::fs::File::open(path)
                                .map_err(|error| error.to_string())?
                                .take(MAX_ANALYSIS_JSON_BYTES as u64 + 1)
                                .read_to_string(&mut text)
                                .map_err(|error| error.to_string())?;
                            if text.len() > MAX_ANALYSIS_JSON_BYTES {
                                return Err(format!(
                                    "Facility JSON exceeds {} MiB",
                                    MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                ));
                            }
                            let facilities = crate::analysis::facilities::import_json(&text)?;
                            cancel.check().map_err(|error| error.to_string())?;
                            Ok(AuthoredInputsReply::Applied {
                                links,
                                facilities: Some(facilities.into()),
                            })
                        })();
                        let _ = tx.send((epoch, revision, result));
                        context.request_repaint();
                    });
                }
                if self.analysis.input_import_rx.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Preparing or validating authored inputs…");
                        if ui
                            .button("Cancel input operation")
                            .on_hover_text("Cancel this operation. A native file picker must finish before another input worker can start.")
                            .clicked()
                            && let Some(cancel) = &self.analysis.input_import_cancel
                        {
                            cancel.cancel();
                        }
                    });
                }
                if self.analysis.editing_inputs && self.analysis.input_import_rx.is_none() {
                    ui.label("Directed-link assumptions (JSON array, bit/s and ms):");
                    ui.add(
                        egui::TextEdit::multiline(std::sync::Arc::<String>::make_mut(
                            &mut self.analysis.link_inputs_json,
                        ))
                        .desired_rows(6)
                        .code_editor(),
                    )
                    .on_hover_text("Each direction is independent. [] removes all overrides; omitted fields use global fallbacks. Radio labels are scoped by node.");
                    ui.label("Facilities (JSON array; null means inventory unavailable):");
                    ui.add(
                        egui::TextEdit::multiline(std::sync::Arc::<String>::make_mut(
                            &mut self.analysis.facility_inputs_json,
                        ))
                        .desired_rows(6)
                        .code_editor(),
                    )
                    .on_hover_text("GraphNode uses attached node reachability. RFPoint needs receiver settings and same-site forward/reverse margin checks.");
                    if ui
                        .add_enabled(
                            self.analysis.input_import_rx.is_none(),
                            egui::Button::new("Validate and apply authored inputs"),
                        )
                        .on_hover_text("Validate on a worker, preserve old values on errors, and record a single undoable change.")
                        .clicked()
                    {
                        let links = self.analysis.link_inputs_json.clone();
                        let facilities = self.analysis.facility_inputs_json.clone();
                        let epoch = self.network_document.epoch;
                        let revision = self.network_document.revision;
                        let ids = self
                            .mesh
                            .nodes()
                            .map(|node| node.id)
                            .collect::<std::collections::HashSet<_>>();
                        let (tx, rx) = std::sync::mpsc::channel();
                        self.analysis.input_import_rx = Some(rx);
                        let ctx = ui.ctx().clone();
                        let cancel = CancellationToken::new();
                        self.analysis.input_import_cancel = Some(cancel.clone());
                        std::thread::spawn(move || {
                            let result = (|| {
                                cancel.check().map_err(|error| error.to_string())?;
                                if links.len() > MAX_ANALYSIS_JSON_BYTES
                                    || facilities.len() > MAX_ANALYSIS_JSON_BYTES
                                {
                                    return Err(format!(
                                        "analysis JSON exceeds {} MiB",
                                        MAX_ANALYSIS_JSON_BYTES / (1024 * 1024)
                                    ));
                                }
                                let links: Vec<DirectedLinkAssumption> =
                                    serde_json::from_str(&links)
                                        .map_err(|e| format!("directed inputs: {e}"))?;
                                if links.len() > 100_000 {
                                    return Err("directed assumptions are limited to 100000 pairs".into());
                                }
                                let mut pairs = std::collections::HashSet::new();
                                for link in &links {
                                    link.validate()?;
                                    if !ids.contains(&link.source_id)
                                        || !ids.contains(&link.target_id)
                                        || !pairs.insert((link.source_id, link.target_id))
                                    {
                                        return Err("directed inputs need unique pairs of existing nodes".into());
                                    }
                                }
                                let facilities: Option<Vec<Facility>> =
                                    serde_json::from_str(&facilities)
                                        .map_err(|e| format!("facility inputs: {e}"))?;
                                if let Some(inventory) = &facilities {
                                    crate::analysis::facilities::validate_inventory(inventory)?;
                                }
                                cancel.check().map_err(|error| error.to_string())?;
                                Ok(AuthoredInputsReply::Applied {
                                    links: links.into(),
                                    facilities: facilities.map(Into::into),
                                })
                            })();
                            let _ = tx.send((epoch, revision, result));
                            ctx.request_repaint();
                        });
                    }
                }
            })
            .header_response
            .on_hover_text("Configure routing objectives, PHY data rates, fade margins, and analysis parameters.");
        let after_profile = self.analysis.profile();
        if after_profile != before_profile {
            self.mesh.config.analysis_profile = Some(after_profile.clone());
            self.analysis.restored_profile = Some(after_profile);
            self.push_command(crate::app::NetworkCommand::SettingsChanged {
                before,
                after: crate::app::NetworkSettings::capture(&self.mesh),
            });
            self.cancel_analysis();
            self.save_network();
        }
    }

    /// Renders the stored outcome as tables, using `outcome_names` and `outcome_direction` so the
    /// view matches the run that produced it rather than the live network.
    fn analysis_result_ui(&mut self, ui: &mut egui::Ui) {
        let state = &self.analysis;
        let Some(outcome) = state.outcome.as_ref() else {
            return;
        };
        let report_key = (state.outcome_fingerprint, state.outcome_duration_ms);
        match outcome {
            AnalysisOutcome::Connectivity(result) => {
                // `all_connected` in the result is always two-way, so the
                // summary is recomputed against the direction the user actually
                // asked for. Otherwise the Downlink/Uplink control would appear
                // to do nothing for this command.
                let served =
                    |status: &crate::analysis::connectivity::NodeConnectivityStatus| match state
                        .outcome_direction
                    {
                        ServiceDirection::Downlink => status.downlink_reachable,
                        ServiceDirection::Uplink => status.uplink_reachable,
                        ServiceDirection::TwoWay => status.two_way_reachable,
                    };
                let requirement = match state.outcome_direction {
                    ServiceDirection::Downlink => "downlink",
                    ServiceDirection::Uplink => "uplink",
                    ServiceDirection::TwoWay => "two-way",
                };
                let disconnected = result.disconnected_count(state.outcome_direction);
                ui.label(if disconnected == 0 {
                    format!("Every node in the analysis has {requirement} backbone service.")
                } else {
                    format!("{disconnected} node(s) lack {requirement} backbone service.")
                });
                ui.label(
                    egui::RichText::new(match result.backbone_components {
                        0 => "No backbone designated.".to_string(),
                        1 => "The backbone forms a single connected group.".to_string(),
                        n => format!(
                            "The backbone is split into {n} groups that are not mutually linked."
                        ),
                    })
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("connectivity_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.statuses.len());
                egui::Grid::new("connectivity_grid")
                    .striped(true)
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.strong("Node");
                        ui.strong("Status");
                        ui.strong("Hops");
                        ui.strong("Backbone");
                        ui.end_row();
                        for status in &result.statuses[rows] {
                            ui.label(state.name_of(status.node));
                            let (text, color) = match (
                                status.two_way_reachable,
                                status.downlink_reachable,
                                status.uplink_reachable,
                            ) {
                                (true, _, _) => ("Two-way", egui::Color32::from_rgb(0, 170, 0)),
                                (_, true, false) => {
                                    ("Downlink only", egui::Color32::from_rgb(220, 160, 60))
                                }
                                (_, false, true) => {
                                    ("Uplink only", egui::Color32::from_rgb(220, 160, 60))
                                }
                                _ => ("Disconnected", egui::Color32::from_rgb(220, 90, 60)),
                            };
                            // Amber one-way states still count as served when
                            // the user only asked for that one direction.
                            let color = if served(status)
                                && color == egui::Color32::from_rgb(220, 160, 60)
                                && state.outcome_direction != ServiceDirection::TwoWay
                            {
                                egui::Color32::from_rgb(0, 170, 0)
                            } else {
                                color
                            };
                            ui.colored_label(color, text);
                            ui.label(
                                status
                                    .hop_count_to_backbone
                                    .map(|h| h.to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                            );
                            ui.label(
                                status
                                    .preferred_backbone
                                    .map(|b| state.name_of(b).to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                            );
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Critical(result) => {
                if result.articulation_points.is_empty() {
                    ui.label(
                        "No articulation points: no single node's failure splits the mutual graph.",
                    );
                } else {
                    ui.label(format!(
                        "{} articulation point(s). {} bridge link(s).",
                        result.articulation_points.len(),
                        result.bridges.len()
                    ));
                }
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("critical_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.articulation_points.len());
                egui::Grid::new("critical_grid")
                    .striped(true)
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.strong("Node");
                        ui.strong("Strands");
                        ui.strong("Splits into");
                        ui.strong("Classification");
                        ui.end_row();
                        for point in &result.articulation_points[rows] {
                            ui.label(state.name_of(point.node));
                            ui.label(point.newly_disconnected_nodes.to_string());
                            ui.label(point.components_created.to_string());
                            if point.newly_disconnected_nodes > 0 {
                                ui.colored_label(
                                    egui::Color32::from_rgb(220, 90, 60),
                                    "Backbone-critical",
                                );
                            } else {
                                // Being an articulation point of an irrelevant
                                // component is not the same as being critical.
                                ui.label("Topology articulation point");
                            }
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Sweep(result) => {
                ui.label(format!(
                    "Failed each of {} node(s) in turn and measured what the rest of the network loses{}.",
                    result.rows.len(),
                    if result.canceled {
                        " — PARTIAL, canceled before finishing"
                    } else {
                        ""
                    }
                ));
                // Name the worst case outright: finding it is the point of the
                // sweep, and a sorted table still makes the reader do the work.
                if let Some(worst) = result.worst.map(|index| &result.rows[index]) {
                    ui.label(if worst.newly_disconnected == 0 {
                        "No single node's failure strands another. Every node has an alternative path.".to_string()
                    } else {
                        format!(
                            "Worst single failure: {} strands {} other node(s).",
                            state.name_of(worst.failed_node),
                            worst.newly_disconnected
                        )
                    });
                }
                ui.label(
                    egui::RichText::new(
                        "Sorted by highest severity, then failed node. Strands counts nodes that lose backbone service, not counting the failed node itself; Largest piece and Pieces describe how the network fragments. CSV includes every scenario in failed-node order.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("sweep_page", report_key));
                let rows = analysis_result_page(ui, page_id, result.rows.len());
                sweep_table_ui(
                    ui,
                    result,
                    &state.outcome_names,
                    rows.start / ANALYSIS_PAGE_ROWS,
                );
            }
            AnalysisOutcome::Route(outcome) => {
                let route = &outcome.route;
                ui.label(format!(
                    "{} hops: {}",
                    route.hop_count,
                    route
                        .nodes
                        .iter()
                        .map(|&n| state.name_of(n))
                        .collect::<Vec<_>>()
                        .join(" -> ")
                ));
                ui.add_space(4.0);
                egui::Grid::new("route_metrics")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Bottleneck margin");
                        ui.label(
                            route
                                .bottleneck_margin_db
                                .map(|m| format!("{m:.1} dB"))
                                .unwrap_or_else(|| "Not available".to_string()),
                        );
                        ui.end_row();
                        ui.strong("Estimated reliability");
                        ui.label(
                            route
                                .expected_reliability
                                .map(|r| format!("{:.4}", r))
                                .unwrap_or_else(|| "Not available".to_string()),
                        );
                        ui.end_row();
                        ui.strong("Throughput, bottleneck bound");
                        ui.label(format_bps(outcome.throughput.bottleneck_bps));
                        ui.end_row();
                        ui.strong("Throughput, interference-aware");
                        ui.label(format_bps(outcome.throughput.interference_aware_bps));
                        ui.end_row();
                        ui.strong("Throughput, serial shared airtime");
                        ui.label(format_bps(outcome.throughput.serial_bps));
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.strong("Weakest link on this route");
                let describe = |edge: Option<u32>| -> String {
                    match edge {
                        Some(ix) => {
                            match outcome.throughput.per_hop.iter().find(|hop| hop.edge == ix) {
                                Some(hop) => format!(
                                    "{} -> {}",
                                    state.name_of(hop.from),
                                    state.name_of(hop.to)
                                ),
                                None => format!("edge {ix}"),
                            }
                        }
                        None => "Not available".to_string(),
                    }
                };
                // Deliberately not collapsed into one score: each bottleneck
                // implies a different fix.
                egui::Grid::new("weakest_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Lowest RF margin");
                        ui.label(describe(outcome.weakest.lowest_rf_margin_edge));
                        ui.end_row();
                        ui.label("Lowest success probability");
                        ui.label(describe(outcome.weakest.lowest_success_prob_edge));
                        ui.end_row();
                        ui.label("Lowest PHY rate");
                        ui.label(describe(outcome.weakest.lowest_phy_rate_edge));
                        ui.end_row();
                        ui.label("Highest latency");
                        ui.label(describe(outcome.weakest.highest_latency_edge));
                        ui.end_row();
                    });
            }
            AnalysisOutcome::Routes(routes) => {
                ui.label(format!("Found {} distinct route(s).", routes.len()));
                ui.add_space(4.0);
                egui::Grid::new("best_paths_grid")
                    .striped(true)
                    .num_columns(5)
                    .show(ui, |ui| {
                        ui.strong("Route");
                        ui.strong("Hops");
                        ui.strong("Reliability");
                        ui.strong("Weakest margin");
                        ui.strong("Path");
                        ui.end_row();
                        for (index, route) in routes.iter().enumerate() {
                            ui.label((index + 1).to_string());
                            ui.label(route.hop_count.to_string());
                            ui.label(
                                route
                                    .expected_reliability
                                    .map(|value| format!("{value:.4}"))
                                    .unwrap_or_else(|| "Not available".to_string()),
                            );
                            ui.label(
                                route
                                    .bottleneck_margin_db
                                    .map(|value| format!("{value:.1} dB"))
                                    .unwrap_or_else(|| "Not available".to_string()),
                            );
                            ui.label(
                                route
                                    .nodes
                                    .iter()
                                    .map(|&node| state.name_of(node))
                                    .collect::<Vec<_>>()
                                    .join(" -> "),
                            );
                            ui.end_row();
                        }
                    });
            }
            AnalysisOutcome::Independent(result) => {
                ui.label(format!(
                    "{} independent route(s) under {} independence.",
                    result.max_route_count,
                    match result.mode {
                        DisjointMode::Edge => "edge",
                        DisjointMode::Node => "node",
                        DisjointMode::Risk => "shared-risk",
                    }
                ));
                for (index, route) in result.routes.iter().enumerate() {
                    ui.label(format!(
                        "  {}. {}",
                        index + 1,
                        route
                            .nodes
                            .iter()
                            .map(|&n| state.name_of(n))
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    ));
                }
                ui.add_space(4.0);
                if !result.min_cut_nodes.is_empty() {
                    ui.label(format!(
                        "Limiting nodes: {}",
                        result
                            .min_cut_nodes
                            .iter()
                            .map(|&n| state.name_of(n))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if !result.min_cut_links.is_empty() {
                    ui.label(format!(
                        "Limiting links: {}",
                        result
                            .min_cut_links
                            .iter()
                            .map(|&(a, b)| format!("{} -> {}", state.name_of(a), state.name_of(b)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                // Graph-disjoint routes can still share a tower or a feed, and
                // that is exactly the failure a redundancy count hides.
                if !result.shared_risk_groups.is_empty() {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 60),
                        format!(
                            "These routes are not risk-independent: they share {}",
                            result.shared_risk_groups.join(", ")
                        ),
                    );
                }
                if !result.shared_nodes.is_empty() {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 60),
                        format!(
                            "Shared nodes: {}",
                            result
                                .shared_nodes
                                .iter()
                                .map(|&n| state.name_of(n))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                }
            }
            AnalysisOutcome::Failure(result) => {
                ui.label(format!("If {} fails:", state.name_of(result.failed_node)));
                egui::Grid::new("failure_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Nodes stranded by this failure");
                        ui.label(result.newly_disconnected.len().to_string());
                        ui.end_row();
                        ui.strong("Served before -> after");
                        ui.label(format!(
                            "{} -> {}",
                            result.baseline_connected, result.surviving_connected
                        ));
                        ui.end_row();
                        ui.strong("Components before -> after");
                        ui.label(format!(
                            "{} -> {}",
                            result.components_before, result.components_after
                        ));
                        ui.end_row();
                        ui.strong("Largest surviving component");
                        ui.label(result.largest_component_after.to_string());
                        ui.end_row();
                        ui.strong("Backbone nodes remaining");
                        ui.label(result.backbone_remaining.to_string());
                        ui.end_row();
                    });
                if result.backbone_remaining == 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 90, 60),
                        "This was the last backbone node, so nothing retains service.",
                    );
                }
                if !result.newly_disconnected.is_empty() {
                    ui.add_space(4.0);
                    ui.strong("Stranded nodes");
                    let page_id = ui.make_persistent_id(("stranded_page", report_key));
                    let rows = analysis_result_page(ui, page_id, result.newly_disconnected.len());
                    for &node in &result.newly_disconnected[rows] {
                        ui.label(format!("• {}", state.name_of(node)));
                    }
                }
            }
            AnalysisOutcome::Service(result) => {
                // State where each figure comes from, and show "Not available" / "Inventory
                // unavailable" rather than letting a missing input read as "nothing was affected".
                ui.label(
                    egui::RichText::new(
                        "Coverage figures come from the retained serving-node raster. Facility figures use the saved inventory and backbone-connected serving sites.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                let optional_f64 = |value: Option<f64>| {
                    value
                        .map(|v| format!("{v:.0}"))
                        .unwrap_or_else(|| "Not available".to_string())
                };
                let optional_u64 = |value: Option<u64>| {
                    value
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "Not available".to_string())
                };
                egui::Grid::new("service_grid")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.strong("Failed node");
                        ui.label(state.name_of(result.failed_node));
                        ui.end_row();
                        ui.strong("Nodes stranded");
                        ui.label(result.newly_disconnected_nodes.len().to_string());
                        ui.end_row();
                        ui.strong("Population losing service");
                        ui.label(optional_f64(result.population_lost));
                        ui.end_row();
                        ui.strong("Coverage cells lost");
                        ui.label(optional_u64(result.coverage_cells_lost));
                        ui.end_row();
                        ui.strong("Redundancy cells lost");
                        ui.label(optional_u64(result.redundancy_cells_lost));
                        ui.end_row();
                        ui.strong("Facilities losing service");
                        ui.label(if result.facility_service.is_none() {
                            "Inventory unavailable".to_string()
                        } else if result.facilities_lost.is_empty() {
                            "None known lost".to_string()
                        } else {
                            format!("{} known lost; listed below.", result.facilities_lost.len())
                        });
                        ui.end_row();
                    });
                if !result.facilities_lost.is_empty() {
                    ui.strong("Facilities losing service");
                    let page_id = ui.make_persistent_id(("lost_facilities_page", report_key));
                    let rows = analysis_result_page(ui, page_id, result.facilities_lost.len());
                    for name in &result.facilities_lost[rows] {
                        ui.label(name);
                    }
                }
                if let Some(facilities) = &result.facility_service {
                    ui.separator();
                    let page_id = ui.make_persistent_id(("facility_details_page", report_key));
                    let rows = analysis_result_page(ui, page_id, facilities.len());
                    egui::Grid::new("facility_service_details")
                        .striped(true)
                        .show(ui, |ui| {
                            ui.strong("Facility");
                            ui.strong("Baseline");
                            ui.strong("After failure");
                            ui.strong("Surviving sites");
                            ui.end_row();
                            let status = |value: Option<bool>| match value {
                                Some(true) => "Served",
                                Some(false) => "Unserved",
                                None => "Unknown",
                            };
                            for row in &facilities[rows] {
                                ui.label(format!("{} [{}]", row.name, row.id));
                                ui.label(status(row.baseline_served));
                                ui.label(status(row.surviving_served));
                                ui.label(
                                    row.surviving_serving_sites
                                        .iter()
                                        .map(|&ix| state.name_of(ix))
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                );
                                ui.end_row();
                            }
                        });
                }
            }
            AnalysisOutcome::Candidates(candidates) => {
                if candidates.is_empty() {
                    ui.label("No candidate sites were selected.");
                    return;
                }
                ui.label(format!(
                    "{} candidates, each added independently to a baseline excluding all candidates. Scores combine available coverage, population, resilience, route and facility gains.",
                    candidates.len()
                ));
                ui.label(
                    egui::RichText::new(
                        "Scores are normalized within this run. Resilience is the reduction in total disconnected surviving fixed targets across identical baseline-node failures; route gain is an exact node-disjoint count change for the chosen pair.",
                    )
                    .weak(),
                );
                ui.add_space(4.0);
                let page_id = ui.make_persistent_id(("candidate_page", report_key));
                let rows = analysis_result_page(ui, page_id, candidates.len());
                egui::Grid::new("candidate_grid")
                    .striped(true)
                    .num_columns(8)
                    .show(ui, |ui| {
                        ui.strong("Candidate");
                        ui.strong("Score");
                        ui.strong("New cells");
                        ui.strong("New population");
                        ui.strong("On backbone");
                        ui.strong("Resilience gain");
                        ui.strong("Route gain");
                        ui.strong("Facility gain");
                        ui.end_row();
                        for candidate in &candidates[rows] {
                            ui.label(candidate.candidate_id.to_string());
                            ui.label(format!("{:.2}", candidate.composite_score));
                            ui.label(candidate.raw_metrics.added_coverage_cells.to_string());
                            ui.label(if candidate.population_gain_available {
                                format!("{:.0}", candidate.raw_metrics.added_population)
                            } else {
                                "Unknown".into()
                            });
                            ui.label(match candidate.backbone_reachable {
                                Some(true) => "Yes",
                                Some(false) => "No",
                                None => "Unknown",
                            });
                            ui.label(candidate.raw_metrics.resilience_gain.to_string());
                            ui.label(candidate.raw_metrics.new_independent_routes.to_string());
                            ui.label(if candidate.facility_gain_available {
                                candidate.raw_metrics.new_facilities_served.to_string()
                            } else {
                                "Unknown".into()
                            });
                            ui.end_row();
                        }
                    });
            }
        }
    }

    /// Result table as CSV, for pasting into a report. `names` are the snapshot's display names
    /// indexed by `NodeIx`, captured with the result. Runs on the worker thread.
    fn analysis_csv_for(outcome: &AnalysisOutcome, names: &[String]) -> String {
        use crate::analysis::export;
        let name_of = |node: NodeIx| {
            names
                .get(usize::from(node))
                .map(String::as_str)
                .unwrap_or("<unknown>")
        };
        match outcome {
            AnalysisOutcome::Connectivity(result) => export::export_connectivity_csv(result),
            AnalysisOutcome::Critical(result) => export::export_articulation_points_csv(result),
            AnalysisOutcome::Route(outcome) => export::export_route_csv(&outcome.route),
            AnalysisOutcome::Routes(routes) => {
                let mut csv = String::from("route,hops,reliability,weakest_margin_db,path\n");
                for (index, route) in routes.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{},{}\n",
                        index + 1,
                        route.hop_count,
                        route
                            .expected_reliability
                            .map(|value| format!("{value:.6}"))
                            .unwrap_or_default(),
                        route
                            .bottleneck_margin_db
                            .map(|value| format!("{value:.1}"))
                            .unwrap_or_default(),
                        route
                            .nodes
                            .iter()
                            .map(|&node| name_of(node))
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    ));
                }
                csv
            }
            // `export_node_failure_csv` takes `resilience::FailureImpactSummary`,
            // which is a different type from the `ServiceImpactSummary` held here, so
            // this arm writes its own row rather than converting between two
            // structs that are still moving.
            AnalysisOutcome::Service(result) => {
                if let Some(facilities) = &result.facility_service {
                    return crate::analysis::facilities::export_service_csv(facilities);
                }
                let mut csv = String::from(
                    "failed_node,stranded_nodes,population_lost,facilities_lost,coverage_cells_lost\n",
                );
                let optional =
                    |value: Option<f64>| value.map(|v| format!("{v:.0}")).unwrap_or_default();
                csv.push_str(&format!(
                    "{},{},{},{},{}\n",
                    name_of(result.failed_node),
                    result.newly_disconnected_nodes.len(),
                    optional(result.population_lost),
                    result.facilities_lost.len(),
                    result
                        .coverage_cells_lost
                        .map(|c| c.to_string())
                        .unwrap_or_default()
                ));
                csv
            }
            AnalysisOutcome::Candidates(candidates) => {
                let mut csv = String::from(
                    "candidate,composite_score,added_coverage_cells,added_population,backbone_reachable,resilience_gain,baseline_disconnected,augmented_disconnected,route_gain,facility_gain
",
                );
                for candidate in candidates {
                    csv.push_str(&format!(
                        "{},{:.4},{},{},{},{},{},{},{},{}
",
                        candidate.candidate_id,
                        candidate.composite_score,
                        candidate.raw_metrics.added_coverage_cells,
                        if candidate.population_gain_available {
                            format!("{:.0}", candidate.raw_metrics.added_population)
                        } else {
                            String::new()
                        },
                        match candidate.backbone_reachable {
                            Some(true) => "yes",
                            Some(false) => "no",
                            None => "unknown",
                        },
                        candidate.raw_metrics.resilience_gain,
                        candidate.raw_metrics.baseline_failure_disconnected,
                        candidate.raw_metrics.augmented_failure_disconnected,
                        candidate.raw_metrics.new_independent_routes,
                        if candidate.facility_gain_available {
                            candidate.raw_metrics.new_facilities_served.to_string()
                        } else {
                            String::new()
                        }
                    ));
                }
                csv
            }
            AnalysisOutcome::Sweep(result) => {
                let mut csv = String::from(
                    "failed_node,newly_disconnected,largest_component_after,components_after,severity,population_lost,coverage_cells_lost
",
                );
                for row in &result.rows {
                    csv.push_str(&format!(
                        "{},{},{},{},{:.3},{},{}
",
                        name_of(row.failed_node),
                        row.newly_disconnected,
                        row.largest_component_after,
                        row.components_after,
                        row.severity,
                        row.population_lost
                            .map(|people| format!("{people:.0}"))
                            .unwrap_or_default(),
                        row.coverage_cells_lost
                            .map(|cells| cells.to_string())
                            .unwrap_or_default()
                    ));
                }
                csv
            }
            AnalysisOutcome::Independent(result) => {
                let mut csv = String::from("route,hops,path,risk_groups\n");
                for (index, route) in result.routes.iter().enumerate() {
                    csv.push_str(&format!(
                        "{},{},{},{}\n",
                        index + 1,
                        route.hop_count,
                        route
                            .nodes
                            .iter()
                            .map(|&n| name_of(n))
                            .collect::<Vec<_>>()
                            .join(" -> "),
                        route.risk_groups.join(" ")
                    ));
                }
                csv
            }
            AnalysisOutcome::Failure(result) => {
                let mut csv = String::from("failed_node,stranded_node\n");
                if result.newly_disconnected.is_empty() {
                    csv.push_str(&format!("{},\n", name_of(result.failed_node)));
                }
                for &node in &result.newly_disconnected {
                    csv.push_str(&format!(
                        "{},{}\n",
                        name_of(result.failed_node),
                        name_of(node)
                    ));
                }
                csv
            }
        }
    }

    /// The `Analysis` top-level menu.
    pub(crate) fn show_analysis_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.menu_button("Recalculate", |ui| {
            let busy = self.is_calculating || self.is_calculating_coverage;
            let has_links = self.mesh.nodes().any(|node| node.enabled && !node.hidden);
            let has_coverage = self.mesh.nodes().any(|node| node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker);
            for (label, links, coverage, available, hover) in [
                ("All Links and Coverage", true, true, has_links || has_coverage, "Recalculate all network links and coverage for every enabled, non-hidden radio node, regardless of selection."),
                ("All Links", true, false, has_links, "Recalculate all network links, regardless of selection."),
                ("Coverage for All Active Radio Nodes", false, true, has_coverage, "Recalculate coverage for every enabled, non-hidden radio node, regardless of selection."),
            ] {
                if ui.add_enabled(!busy && available, egui::Button::new(label)).on_hover_text(hover).on_disabled_hover_text(if busy { "Wait for the current calculation to finish." } else { "Add an enabled, non-hidden node with a radio for coverage calculations." }).clicked() {
                    if links { self.trigger_recalculation(&ctx, None); }
                    if coverage { self.trigger_coverage_for_all(&ctx); }
                    self.show_calculation_dialog = true;
                    ui.close();
                }
            }
        }).response.on_hover_text("Recalculate links and coverage across the network, regardless of selection.");
        if ui
            .button("Reports…")
            .on_hover_text("Rank nodes by modeled population or area covered and create a report.")
            .clicked()
        {
            self.coverage_reports.open = true;
            ui.close();
        }
        ui.separator();
        self.show_analysis_calculations(ui, true);

        ui.separator();
        if ui
            .button("Packet Delivery…")
            .on_hover_text("Open the Packet Delivery workbench (map-wide, single target point, or drawn target circle probability analysis).")
            .clicked()
        {
            self.open_packet_delivery_window();
            ui.close();
        }
        if ui
            .button("Analysis Results")
            .on_hover_text("Show the results panel and the assumptions behind the last run.")
            .clicked()
        {
            self.analysis.show_window = true;
            ui.close();
        }
    }

    fn show_analysis_calculations(&mut self, ui: &mut egui::Ui, include_workbenches: bool) {
        let ctx = ui.ctx().clone();
        let command = |ui: &mut egui::Ui,
                       app: &mut RidgeCastApp,
                       kind: AnalysisKindUi,
                       label: &str,
                       hover: &str| {
            // The same checklist serves both states, so the requirements are
            // visible before the command is reachable, not only after it fails.
            // Evaluated once: this runs per item on every frame the menu is open.
            let requirements = app.analysis_requirements(kind);
            let enabled = !requirements.iter().any(Requirement::blocking);
            let hover_text = describe_requirements(hover, &requirements);
            let response = ui
                .add_enabled(enabled, egui::Button::new(label))
                .on_hover_text(hover_text.clone())
                .on_disabled_hover_text(hover_text);
            if response.clicked() {
                app.start_analysis(&ctx, kind);
                ui.close();
            }
        };

        ui.menu_button("Network Health", |ui| {
            command(
                ui,
                self,
                AnalysisKindUi::BackboneConnectivity,
                "Backbone Connectivity",
                "Check which nodes can reach the designated backbone, and in which direction.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::CriticalNodes,
                "Critical Nodes / Articulation Points",
                "Find nodes whose failure would split the network.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::NMinusOneSweep,
                "Single-Node Failure Sweep (N-1)",
                "Fail every node in turn and rank the damage.",
            );
        })
        .response
        .on_hover_text("Analyze connectivity, topology bottlenecks, and single-node failures.");

        ui.menu_button("Routes", |ui| {
            self.analysis_route_direction_ui(ui);
            let requirements = self.analysis_requirements(AnalysisKindUi::BestPaths);
            let enabled = !requirements.iter().any(Requirement::blocking);
            let hover_text = describe_requirements(
                "Compare up to five distinct routes between the two selected nodes.",
                &requirements,
            );
            let response = ui
                .add_enabled(enabled, egui::Button::new("Best 5 Routes…"))
                .on_hover_text(hover_text.clone())
                .on_disabled_hover_text(hover_text);
            if response.clicked() {
                self.open_best_paths_dialog();
                ui.close();
            }
            command(
                ui,
                self,
                AnalysisKindUi::BestRoute,
                "Best Route",
                "Find the best route between the two selected nodes, with its weakest link \
                 and throughput.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::IndependentRoutes,
                "Independent Routes",
                "Count how many genuinely independent routes exist between two nodes.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::Throughput,
                "End-to-End Throughput",
                "Estimate multi-hop throughput under three contention models.",
            );
            if include_workbenches {
                ui.separator();
                if ui
                    .button("Packet Delivery…")
                    .on_hover_text("Estimate end-to-end packet RX chance from any map point or node to a point, circle, or across the network.")
                    .clicked()
                {
                    self.open_packet_delivery_window();
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Compare routes, throughput, and packet delivery probabilities between origins and targets.");

        ui.menu_button("Failure & Service Impact", |ui| {
            command(
                ui,
                self,
                AnalysisKindUi::NodeFailure,
                "Simulate Selected Node Failure",
                "Show what the selected node's failure would cost, without changing the project.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::PopulationService,
                "Population Service",
                "Measure population coverage under baseline and failure scenarios.",
            );
            command(
                ui,
                self,
                AnalysisKindUi::FacilityService,
                "Critical Facility Service",
                "Measure critical facility connectivity under baseline and failure scenarios.",
            );
        })
        .response
        .on_hover_text("Measure baseline service and the impact of selected-node failure.");

        ui.menu_button("Planning", |ui| {
            if include_workbenches {
                if ui.button("Site Finder").on_hover_text("Scan the map area to evaluate potential transmitter sites.").clicked() { self.show_site_finder_window = true; ui.close(); }
                if ui.button("Transmitter Height Impact…")
                    .on_hover_text("Compare one enabled transmitter at different antenna heights without changing its saved settings. Show gained and lost coverage, or export an animated GIF.")
                    .clicked() {
                    self.open_height_study();
                    ui.close();
                }
            }
            command(
                ui,
                self,
                AnalysisKindUi::RankCandidates,
                "Rank Candidate Sites",
                "Evaluate and rank candidate sites by coverage and resilience added.",
            );
        })
        .response
        .on_hover_text(if include_workbenches {
            "Open Site Finder, transmitter height comparisons, and candidate site ranking."
        } else {
            "Calculate and tabulate the coverage and resilience added by candidate sites."
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_graph_readiness_uses_completed_input_identity_even_without_edges() {
        assert_eq!(
            incomplete_link_graph_reason(false, false, Some("inputs")),
            None
        );
        assert!(
            incomplete_link_graph_reason(true, false, Some("inputs"))
                .unwrap()
                .contains("finish")
        );
        assert!(
            incomplete_link_graph_reason(false, true, None)
                .unwrap()
                .contains("interrupted")
        );
        assert!(
            incomplete_link_graph_reason(false, false, None)
                .unwrap()
                .contains("Calculate")
        );
    }

    #[test]
    fn ordered_route_endpoints_follow_the_directed_graph() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        use crate::graph::routing::MeshNetwork;
        let mut mesh = MeshNetwork::new();
        for id in [3, 7] {
            mesh.add_node(NodeProfile {
                id,
                enabled: true,
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 7,
            target_id: 3,
            path_loss_db: 120.0,
            snr_db: 10.0,
            rsl_dbm: -92.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let (snapshot, _) = crate::analysis::builder::build_snapshot(&mesh, &Default::default());
        let selected = [3, 7].into_iter().collect();
        let selection_pair = |selection_order| {
            crate::app::independent_paths::selected_pair(selection_order, &selected).unwrap()
        };
        let route = |(source, destination)| {
            let ix = |id| {
                snapshot
                    .nodes
                    .iter()
                    .find(|node| node.project_id == id)
                    .unwrap()
                    .ix
            };
            find_best_route(
                &snapshot,
                &RouteRequest {
                    source: ix(source),
                    destination: ix(destination),
                    policy: margin_policy(0.0),
                    objective: RouteObjective::FewestHops,
                    minimum_margin_db_tenths: None,
                    avoid_nodes: Vec::new(),
                    avoid_risk_groups: Vec::new(),
                },
            )
        };
        let first_selected = selection_pair(&[7, 3]);
        assert!(route(apply_route_swap(first_selected, 1, None)).is_some());
        let fallback = selection_pair(&[]);
        assert!(route(apply_route_swap(fallback, 1, None)).is_none());
        assert!(route(apply_route_swap(fallback, 1, Some((1, fallback)))).is_some());
    }

    #[test]
    fn analysis_result_pager_renders_bounded_pages_and_clamps_reused_state() {
        use crate::app::test_frame::RunTestFrame;
        let ctx = egui::Context::default();
        let id = egui::Id::new("analysis-pager-fixture");
        for (total, page, expected_count, first, last) in [
            (251, 0, 100, 0, 99),
            (251, 2, 51, 200, 250),
            (5, usize::MAX, 5, 0, 4),
        ] {
            ctx.data_mut(|data| data.insert_temp(id, page));
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1600.0, 10_000.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    for row in analysis_result_page(ui, id, total) {
                        ui.label(format!("Row {row}"));
                    }
                },
            );
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with("Row ") => {
                        Some(text.galley.text().to_owned())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(labels.len(), expected_count);
            assert_eq!(labels.first().unwrap(), &format!("Row {first}"));
            assert_eq!(labels.last().unwrap(), &format!("Row {last}"));
        }
        assert_eq!(ctx.data(|data| data.get_temp::<usize>(id)), Some(0));
    }

    #[test]
    fn analysis_result_connectivity_totals_and_csv_cover_rows_beyond_current_page() {
        let display = ConnectivityDisplay::prepare(BackboneConnectivityResult {
            all_connected: false,
            backbone_components: 1,
            statuses: (0..251)
                .map(
                    |index| crate::analysis::connectivity::NodeConnectivityStatus {
                        node: index,
                        downlink_reachable: index != 250,
                        uplink_reachable: index != 0 && index != 250,
                        two_way_reachable: index != 0 && index != 250,
                        hop_count_to_backbone: Some(1),
                        preferred_backbone: Some(1),
                    },
                )
                .collect(),
        });
        assert_eq!(display.disconnected_count(ServiceDirection::Downlink), 1);
        assert_eq!(display.disconnected_count(ServiceDirection::Uplink), 2);
        assert_eq!(display.disconnected_count(ServiceDirection::TwoWay), 2);
        let csv =
            RidgeCastApp::analysis_csv_for(&AnalysisOutcome::Connectivity(Box::new(display)), &[]);
        let rows: Vec<_> = csv.lines().skip(1).collect();
        assert_eq!(rows.len(), 251);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.split(',').next().unwrap(), index.to_string());
        }
    }

    fn sweep_fixture(rows: usize) -> NMinusOneResult {
        NMinusOneResult {
            rows: (0..rows)
                .map(|index| crate::analysis::sweep::NMinusOneRow {
                    failed_node: index as NodeIx,
                    newly_disconnected: index,
                    largest_component_after: 1,
                    components_after: 1,
                    severity: if index == 0 { 1.0 } else { 5.0 },
                    population_lost: (index == 1).then_some(123.0),
                    coverage_cells_lost: None,
                })
                .collect(),
            scope_size: rows,
            canceled: false,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn sweep_display_prepares_severity_ties_and_metadata_without_reordering_model() {
        let display = SweepDisplay::prepare(sweep_fixture(3));
        assert_eq!(display.order, [1, 2, 0]);
        assert_eq!(display.worst, Some(1));
        assert!(display.has_demand);
        assert_eq!(
            display
                .rows
                .iter()
                .map(|row| row.failed_node)
                .collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            display
                .rows
                .iter()
                .map(|row| row.severity)
                .collect::<Vec<_>>(),
            [1.0, 5.0, 5.0]
        );
    }

    #[test]
    fn sweep_display_pages_bound_rows_and_clamp_an_old_page() {
        let display = SweepDisplay::prepare(sweep_fixture(251));
        assert_eq!(display.page_range(0), 0..100);
        assert_eq!(display.page_range(1), 100..200);
        assert_eq!(display.page_range(2), 200..251);
        assert_eq!(display.page_range(usize::MAX), 200..251);
        assert_eq!(SweepDisplay::prepare(sweep_fixture(0)).page_range(0), 0..0);
    }

    #[test]
    fn sweep_display_renders_only_one_page_and_csv_keeps_every_raw_row() {
        use crate::app::test_frame::RunTestFrame;
        let display = SweepDisplay::prepare(sweep_fixture(251));
        let names: Vec<_> = (0..251).map(|index| format!("Site {index}")).collect();
        for (page, expected) in [(0, 100), (1, 100), (2, 51)] {
            let ctx = egui::Context::default();
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1600.0, 10_000.0),
                    )),
                    ..Default::default()
                },
                |ui| sweep_table_ui(ui, &display, &names, page),
            );
            let rendered_names = output.shapes.iter().filter(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("Site "))
            }).count();
            assert_eq!(
                rendered_names, expected,
                "the egui table must render only its current page"
            );
        }
        let csv =
            RidgeCastApp::analysis_csv_for(&AnalysisOutcome::Sweep(Box::new(display)), &names);
        let rows: Vec<_> = csv.lines().skip(1).collect();
        assert_eq!(rows.len(), 251);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.split(',').next().unwrap(), format!("Site {index}"));
        }
    }

    /// The menu asks the merge mode whether coverage records a per-cell serving
    /// breakdown, instead of scanning the raster for one. That is only sound
    /// while it matches the condition in `trigger_coverage_calculation` that
    /// decides whether to collect per-cell margins at all — if the two drift,
    /// the analyses silently lose their demand columns, or claim to have them
    /// and do not.
    #[test]
    fn the_serving_node_modes_match_the_coverage_calculation() {
        use crate::app::CoverageMergeMode as Mode;

        // Collects margins: these three keep `HexCell::best_unit`.
        assert!(records_serving_nodes(Mode::BestUnit));
        assert!(records_serving_nodes(Mode::Redundancy));
        assert!(records_serving_nodes(Mode::UniqueCoverage));

        // Does not: a plain strongest-signal merge keeps no per-node detail.
        assert!(!records_serving_nodes(Mode::MaxFadeMargin));
    }

    /// Result guards notice actual authored/RF mutations, while mere reads and
    /// an unchanged editor do not force a worker restart.
    #[test]
    fn the_fingerprint_tracks_live_graph_edits_and_frequency() {
        use crate::graph::models::NodeProfile;
        use crate::graph::routing::MeshNetwork;

        let node = |id: u32, lat: f64| NodeProfile {
            id,
            lat,
            lon: -122.0,
            ..NodeProfile::default()
        };

        let mut mesh = MeshNetwork::new();
        for (id, lat) in [(1, 47.1), (2, 47.2), (3, 47.3)] {
            mesh.add_node(node(id, lat));
        }
        let original = fingerprint_of(&mesh);
        mesh.update_node(1, mesh.get_node(1).unwrap().clone());
        let _ = mesh.systems_mut();
        assert_eq!(fingerprint_of(&mesh), original);
        for change in 0..3 {
            let before = fingerprint_of(&mesh);
            let mut edited = mesh.get_node(2).unwrap().clone();
            match change {
                0 => edited.lat = 47.9,
                1 => edited.is_backbone = true,
                _ => edited.shared_risk_groups.push("shared-tower".into()),
            }
            mesh.update_node(2, edited);
            assert_ne!(fingerprint_of(&mesh), before);
        }
        let before_frequency = fingerprint_of(&mesh);
        mesh.frequency_mhz += 1.0;
        assert_ne!(fingerprint_of(&mesh), before_frequency);
        let before_link = fingerprint_of(&mesh);
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 120.0,
            snr_db: 10.0,
            rsl_dbm: -92.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        assert_ne!(fingerprint_of(&mesh), before_link);
        let before_clear = fingerprint_of(&mesh);
        mesh.clear_links();
        assert_ne!(fingerprint_of(&mesh), before_clear);
    }

    /// Pins the LoRa rate formula against values a radio's own settings screen
    /// would report, so a wrong preset shows up here rather than as a plausible
    /// but wrong throughput estimate.
    #[test]
    fn lora_rates_match_the_published_mode_figures() {
        // MeshCore's US default: SF7, 50 kHz, CR 4/5.
        assert!((lora_kbit_per_second(7, 50.0, 5) - 2.1875).abs() < 0.001);
        // Meshtastic LongFast: SF11, 250 kHz, CR 4/5.
        assert!((lora_kbit_per_second(11, 250.0, 5) - 1.074).abs() < 0.001);
        // Meshtastic ShortFast: SF7, 250 kHz, CR 4/5.
        assert!((lora_kbit_per_second(7, 250.0, 5) - 10.9375).abs() < 0.001);
        // Halving the bandwidth halves the rate; a weaker coding rate raises it.
        assert!(
            (lora_kbit_per_second(11, 125.0, 5) - lora_kbit_per_second(11, 250.0, 5) / 2.0).abs()
                < 1e-9
        );
        assert!(lora_kbit_per_second(11, 250.0, 8) < lora_kbit_per_second(11, 250.0, 5));
    }

    #[test]
    fn the_default_rate_is_the_meshcore_default_and_presets_agree() {
        let presets = phy_rate_presets();
        let meshcore = presets
            .iter()
            .find(|preset| preset.label == "MeshCore default")
            .expect("the MeshCore preset must exist");
        assert_eq!(default_phy_rate_kbps(), meshcore.kbit_per_second);

        // The two mesh stacks use different modulation, so a preset list that
        // reported one rate for both would mean one of them had been mis-entered.
        let longfast = presets
            .iter()
            .find(|preset| preset.label == "Meshtastic LongFast")
            .expect("the LongFast preset must exist");
        assert!(meshcore.kbit_per_second > longfast.kbit_per_second);

        // The two packet presets are baud rates on binary modulation, where one
        // symbol carries one bit, so kbaud and kbit/s coincide.
        let aprs: Vec<f64> = presets
            .iter()
            .filter(|preset| preset.label.starts_with("APRS"))
            .map(|preset| preset.kbit_per_second)
            .collect();
        assert_eq!(aprs, vec![1.2, 9.6]);

        // "Unknown" must stay zero: that is what makes throughput report
        // Not available rather than inventing a figure.
        assert!(
            presets
                .iter()
                .any(|preset| preset.label == "Unknown" && preset.kbit_per_second == 0.0)
        );
    }

    #[test]
    fn an_unknown_rate_leaves_the_snapshot_without_one() {
        let mut state = AnalysisUiState::default();
        assert!(state.snapshot_options(0).nominal_phy_rate_bps.is_some());

        state.phy_rate_kbps = 0.0;
        assert_eq!(state.snapshot_options(0).nominal_phy_rate_bps, None);
        assert!(state.describe_policy().contains("no PHY rate"));

        // A rate in kbit/s reaches the analysis layer in bit/s.
        state.phy_rate_kbps = 9.6;
        assert_eq!(
            state.snapshot_options(0).nominal_phy_rate_bps,
            Some(9_600.0)
        );
    }
}
