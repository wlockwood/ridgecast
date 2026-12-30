//! Top-level menus and their lightweight dialogs.

mod add_node;
mod bulk_add;
pub(crate) mod inventory;
mod radio_settings;
mod status;

use super::{menu_tooltip::FileMenuHelp, window_layout};
use crate::app::bulk_parse::columns::ColumnMapping;
use crate::app::bulk_parse::{BulkAddMode, BulkParseSource, OFF_THREAD_DROP_BYTES};
use crate::app::ui::bulk_tags::{self, ALL_TAGS, Delimiter, TagContext, TagGroup};
use crate::app::{
    CoverageMergeMode, LinkViewMode, NetworkCommand, NodeIconView, NodeNameView, RidgeCastApp,
    ViewMode,
};
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

const IMPORT_REQUIRES_LOCAL: &str = "This import adds sites to a local network. Open a local network, or use Export Local Copy and open the exported file.";
const BUNDLE_BUSY: &str =
    "Wait for the current bundle operation, or choose Cancel in the Project Bundle window.";

pub(crate) struct BulkSubmit {
    inventory: bool,
    epoch: u64,
    authored_revision: u64,
    topology_revision: u64,
    cancel: Arc<AtomicBool>,
    receiver: Option<mpsc::Receiver<Result<PreparedBulkAdd, String>>>,
}

impl Drop for BulkSubmit {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Move the entire channel, including any queued graph and history.
        // A racing send is then retired on a worker even if cancellation
        // arrives between preparation and publication.
        if self.inventory
            && let Some(receiver) = self.receiver.take()
        {
            rayon::spawn(move || drop(receiver));
        }
    }
}

struct PreparedBulkAdd {
    mesh: crate::graph::routing::MeshNetwork,
    command: NetworkCommand,
    ids: std::collections::HashSet<crate::graph::models::NodeId>,
    view: Option<crate::app::added_node_view::AddedNodeView>,
    report: Option<String>,
}

struct BulkNodeDefaults {
    group_target: crate::graph::models::ImportGroupTarget,
    hex_resolution_m: f64,
    angular_resolution_deg: f64,
}

struct BuiltBulkNodes {
    nodes: Vec<crate::graph::models::NodeProfile>,
    problems: Vec<String>,
    groups: Option<NetworkCommand>,
}

/// How many matched records the bulk-add preview lists before summarizing.
const BULK_PREVIEW_ROWS: usize = 25;
/// How many custom attribute chips are shown inline on a single preview row before summarizing.
const BULK_PREVIEW_INLINE_ATTRS: usize = 4;
/// How many failed values the post-import report names individually.
const BULK_REPORTED_PROBLEMS: usize = 20;
const STATUS_PROGRESS_WIDTH: f32 = 112.0;

fn coordinate_error(reason: &str) -> String {
    format!(
        "Unable to parse coordinates: {reason}\n\nExamples (latitude, longitude):\nDecimal: 45.8383, -120.333\nWith directions: 45.8383 N, 120.333 W\nDegrees/minutes/seconds: 45°57'10\"N, 123°56'19\"W\nMixed: 45.8383 N, 123°56'19\"W\n\nLatitude must be between -90 and 90; longitude between -180 and 180. Minutes and seconds must be less than 60, and signs must agree with directions."
    )
}

fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn reset_text_edit_state(ctx: &egui::Context, id: egui::Id) {
    fn cleared<T: Default>(_: T) -> T {
        T::default()
    }
    if let Some(state) = egui::TextEdit::load_state(ctx, id) {
        cleared(state).store(ctx, id);
    }
}

fn render_bulk_large_preview(
    ui: &mut egui::Ui,
    summary: &crate::app::bulk_parse::BulkInputSummary,
    cached_line_count: Option<usize>,
) {
    let line_desc = match summary.exact_line_count.or(cached_line_count) {
        Some(lines) => format!("{lines} lines, {}", format_byte_size(summary.byte_len)),
        None => format_byte_size(summary.byte_len),
    };
    ui.weak(format!(
        "Large input ({line_desc}) — showing a read-only preview of the first {} lines so the UI stays responsive. All lines are still parsed in full.",
        summary.preview_lines.len()
    ));
    egui::ScrollArea::both()
        .id_salt("bulk_add_large_preview")
        .auto_shrink([false, true])
        .max_height(140.0)
        .show(ui, |ui| {
            for line in &summary.preview_lines {
                ui.add(
                    egui::Label::new(egui::RichText::new(line).monospace().small())
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
            if summary.has_more_lines {
                ui.weak(
                    "… additional lines or text truncated in preview; full input is still parsed.",
                );
            }
        });
}

/// Names the step behind a status-bar progress bar, so the compact readout can
/// still say whether the run is downloading or solving.
fn step_hover(tracker: &crate::app::calc_phases::PhaseTracker) -> String {
    match crate::app::ui::progress_steps::active_step_summary(tracker) {
        Some(summary) => format!("{summary}\n\nClick to open Calculation Progress for every step."),
        None => "Click to open Calculation Progress for every step of this run.".to_string(),
    }
}

/// Makes a status-bar progress readout open the Calculation Progress window when
/// clicked, with `hover` as its tooltip. Returns whether it was clicked.
fn progress_link(response: egui::Response, hover: String) -> bool {
    response
        .interact(egui::Sense::click())
        .on_hover_text(hover)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn status_progress(ui: &mut egui::Ui, progress: f32, text: String) -> egui::Response {
    ui.add(
        egui::ProgressBar::new(progress)
            .text(text)
            .desired_width(STATUS_PROGRESS_WIDTH),
    )
}

fn status_readout(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(STATUS_PROGRESS_WIDTH, ui.spacing().interact_size.y),
        egui::Sense::hover(),
    );
    ui.put(rect, egui::Label::new(text).truncate())
}

fn recent_network_label(
    entry: &crate::config::RecentNetwork,
    entries: &[crate::config::RecentNetwork],
) -> String {
    let path = entry.path();
    let filename = || {
        path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    };
    let Some(online) = entry.online() else {
        return filename();
    };
    let mut label = format!("{} · {}", online.title, online.role.label());
    let mut same_titles = entries
        .iter()
        .filter(|other| other.path() != path)
        .filter_map(crate::config::RecentNetwork::online)
        .filter(|other| other.title == online.title);
    if same_titles.clone().next().is_some() {
        label.push_str(" · ");
        label.push_str(&online.host);
    }
    if same_titles.any(|other| other.host == online.host && other.role == online.role) {
        label.push_str(" · ");
        label.push_str(&filename());
    }
    label
}

/// Whether a tag survives the picker's filter box. Tag names and aliases are
/// already lowercase, so only the prose fields need folding.
fn tag_matches_filter(tag: &bulk_tags::BulkTag, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    tag.name.contains(filter)
        || tag.label.to_ascii_lowercase().contains(filter)
        || tag.unit.to_ascii_lowercase().contains(filter)
        || tag.aliases.iter().any(|alias| alias.contains(filter))
}

/// Spells out a record's captured tags with the field names and units the node
/// editor uses, for the bulk-add preview's tooltip.
fn describe_captured_tags(values: &[bulk_tags::ParsedTagValue]) -> String {
    values
        .iter()
        .map(|value| match bulk_tags::tag_by_name(value.tag) {
            Some(tag) if tag.unit.is_empty() => format!("{}: {}", tag.label, value.raw),
            Some(tag) => format!("{}: {} {}", tag.label, value.raw, tag.unit),
            None => format!("{}: {}", value.tag, value.raw),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keeps a sample cell short enough that the column list stays readable.
fn truncate_cell(cell: &str) -> String {
    const MAX_CHARS: usize = 24;
    if cell.chars().count() <= MAX_CHARS {
        return cell.to_string();
    }
    let kept: String = cell.chars().take(MAX_CHARS - 1).collect();
    format!("{}…", kept)
}

/// Summarizes the values a bulk import could not apply. The nodes are created
/// either way, so this reports what was dropped rather than a failed import.
fn bulk_import_report(problems: &[String]) -> String {
    let mut report = format!(
        "{} imported value(s) could not be applied. The nodes were still created, without those settings.\n\n",
        problems.len()
    );
    for problem in problems.iter().take(BULK_REPORTED_PROBLEMS) {
        report.push_str(&format!("• {}\n", problem));
    }
    if problems.len() > BULK_REPORTED_PROBLEMS {
        report.push_str(&format!(
            "... and {} more.\n",
            problems.len() - BULK_REPORTED_PROBLEMS
        ));
    }
    report
}

impl RidgeCastApp {
    /// A menu item for `command` with its shortcut text. Enablement mirrors the command's
    /// preconditions (undo/redo stacks, selection, save in flight), and clicking closes the menu.
    fn menu_command_button(
        &mut self,
        ui: &mut egui::Ui,
        command: crate::app::menu_commands::MenuCommand,
        label: &str,
        hover: &str,
        file_help: Option<&mut FileMenuHelp>,
    ) {
        use crate::app::menu_commands::MenuCommand;
        let blocker = match command {
            MenuCommand::Undo => self
                .network_history_blocker(self.history.undo_stack.last())
                .or(self
                    .history
                    .undo_stack
                    .is_empty()
                    .then_some("No network edit is available to undo.")),
            MenuCommand::Redo => self
                .network_history_blocker(self.history.redo_stack.last())
                .or(self
                    .history
                    .redo_stack
                    .is_empty()
                    .then_some("No undone network edit is available to redo.")),
            MenuCommand::Delete if !self.can_edit_shared_nodes() => {
                Some(super::windows::VIEW_ONLY_NETWORK)
            }
            MenuCommand::Delete if self.selection.selected_nodes.is_empty() => {
                Some("Select at least one node first.")
            }
            MenuCommand::Save if self.is_online_network() => self.online_save_blocker(),
            MenuCommand::SaveAs if self.is_online_network() && self.online_networks.is_busy() => {
                Some("Wait for the current online network operation to finish.")
            }
            MenuCommand::Save | MenuCommand::SaveAs if self.document_save.is_saving() => {
                Some("Wait for the current save to finish.")
            }
            MenuCommand::New if self.online_networks.blocks_transition() => Some(
                "Wait for the current online operation to finish before starting a new network.",
            ),
            _ => None,
        };
        let shortcut = ui.ctx().format_shortcut(&command.shortcut());
        let response = ui.add_enabled(
            blocker.is_none(),
            egui::Button::new(label).shortcut_text(shortcut),
        );
        let clicked = if let Some(help) = file_help {
            help.item(response, hover, blocker)
        } else {
            response
                .on_hover_text(hover)
                .on_disabled_hover_text(blocker.unwrap_or(hover))
                .clicked()
        };
        if clicked {
            self.run_menu_command(ui.ctx(), command);
            ui.close();
        }
    }

    /// A File-menu item that starts an import/export. Disabled while another file operation is
    /// running; Export Links also needs at least one calculated link.
    fn menu_file_button(
        &mut self,
        ui: &mut egui::Ui,
        command: crate::app::file_commands::FileCommand,
        label: &str,
        hover: &str,
        file_help: Option<&mut FileMenuHelp>,
    ) {
        let has_data = !matches!(command, crate::app::file_commands::FileCommand::ExportLinks)
            || self.mesh.links().next().is_some();
        let blocked = if self.is_online_network() && command.imports_into_network() {
            Some(IMPORT_REQUIRES_LOCAL)
        } else if self.menu_files.is_busy() {
            Some("Finish the current file operation or close its file picker, then try again.")
        } else if !has_data {
            Some(
                "Calculate network links and wait for at least one link to appear before exporting.",
            )
        } else {
            None
        };
        let response = ui.add_enabled(blocked.is_none(), egui::Button::new(label));
        let clicked = if let Some(help) = file_help {
            help.item(response, hover, blocked)
        } else {
            response
                .on_hover_text(hover)
                .on_disabled_hover_text(blocked.unwrap_or_default())
                .clicked()
        };
        if clicked {
            self.request_menu_file(ui.ctx(), command);
            ui.close();
        }
    }

    fn show_file_export_menu(&mut self, ui: &mut egui::Ui, help: &mut FileMenuHelp) {
        use crate::app::file_commands::FileCommand;

        if help.button(ui, "Interactive Map (HTML)…",
            "Share sites, links, and calculated radio coverage as one interactive HTML file that opens in a web browser. Reopen here to check a running export.", None)
        {
            self.web_map_export.open = true;
            ui.close();
        }
        if let Some(control) = &self.menu_files.chirp {
            if help.button(
                ui,
                "Cancel CHIRP export",
                "Stop writing the CSV before publication. A completed file is kept.",
                None,
            ) {
                control.cancel();
            }
        } else if self.experimental_enabled() {
            self.menu_file_button(ui,FileCommand::ExportChirp,"Repeaters to CHIRP CSV…","Export enabled repeater records, including hidden radios. Digital codes are comments. Verify channels and equipment before use.", Some(help));
        }
        self.menu_file_button(ui, FileCommand::ExportLinks, "Links to CSV…", "Save calculated links in a file you can open in a spreadsheet. Each direction gets its own row.", Some(help));
        if help.button(ui, "geojson.io Link…",
            "Create a link that contains the sites and any calculated links or coverage you choose. Anyone with the URL can open the map.",
            (self.mesh.node_count() == 0).then_some("Add at least one node to create a geojson.io map link."))
        {
            self.open_geojson_link_export();
            ui.close();
        }
        if help.button(ui, "GIS Data (KML, GeoJSON, GeoTIFF)…",
            "Save sites, links, and completed coverage for use in GIS tools. Choose the formats and whether to include custom reference layers.", None)
        {
            self.gis.show_gis_export_dialog = true;
            ui.close();
        }
        if help.button(ui, "Project Bundle…",
            "Package the network, custom map layers and calculation settings. Omit inventory source and external ID bindings.", self.project_bundle.busy().then_some(BUNDLE_BUSY))
        {
            self.export_project_bundle(ui.ctx(), false);
            ui.close();
        }
        if !self.is_online_network() && help.button(ui, "Project Bundle with Inventory IDs…",
            "Include private source names and external IDs in this bundle. Use only with trusted inventory editors.", self.project_bundle.busy().then_some(BUNDLE_BUSY))
        {
            self.export_project_bundle(ui.ctx(), true);
            ui.close();
        }

        let packet_visible = self.active_coverage_overlay()
            == crate::app::coverage_workspace::ActiveCoverageOverlay::PacketDelivery;
        let image_unavailable = if crate::app::coverage_export::is_running() {
            Some("Wait for the current coverage image export to finish.")
        } else if !packet_visible && self.exportable_coverage().is_empty() {
            Some("Calculate coverage and wait for the full result before exporting an RF image.")
        } else if self.visible_bounds.is_none() {
            Some("Wait for the map to appear before saving the area you see.")
        } else {
            None
        };
        if help.button(ui, "Coverage Image…",
            "Save the current map view with completed RF coverage or a Height Study impact map. If Packet Delivery is showing, use Show RF coverage in the export dialog before saving.", image_unavailable)
        {
            self.set_map_dimension(super::map_3d::MapDimension::TwoD, ui.ctx());
            crate::app::coverage_export::open_dialog();
            ui.close();
        }
        let analysis = ui.menu_button("Analysis Results", |ui| {
            self.show_analysis_export_menu(ui);
            help.include(ui);
        });
        help.item(
            analysis.response,
            "Open the tools that calculate and export reports, scans, and analysis results.",
            None,
        );
        help.include(ui);
    }

    fn show_analysis_export_menu(&mut self, ui: &mut egui::Ui) {
        if ui
            .button("Coverage Reports…")
            .on_hover_text("Rank sites by how many people or how much area their calculated coverage reaches. From the finished coverage run, generate and save a printable HTML report.")
            .clicked()
        {
            self.coverage_reports.open = true;
            ui.close();
        }
        if ui
            .button("Site Finder Results…")
            .on_hover_text("Run or reopen a candidate site scan. Use the Results menu to save the scan as JSON or export an image.")
            .clicked()
        {
            self.site_scan.show_site_finder_window = true;
            ui.close();
        }
        if ui
            .button("Height Study GIF…")
            .on_hover_text("Select a radio site to compare its coverage at different antenna heights and export an animated GIF.")
            .clicked()
        {
            self.open_height_study_gif();
            ui.close();
        }
        if ui
            .button("Height Study Web Page…")
            .on_hover_text("Select a radio site to compare its coverage at different antenna heights and save an interactive web page.")
            .clicked()
        {
            self.open_height_study_web_page();
            ui.close();
        }
        if ui
            .button("Packet Delivery Results…")
            .on_hover_text("Calculate packet delivery from a chosen origin, then copy the result tables as CSV or the report as JSON.")
            .clicked()
        {
            self.open_packet_delivery_window();
            ui.close();
        }
        if ui
            .button("Analysis Table…")
            .on_hover_text("Run a network health, routing, or service analysis. Copy the results as CSV or copy the full report as JSON.")
            .clicked()
        {
            self.analysis.show_window = true;
            ui.close();
        }
    }

    /// Dispatches keyboard shortcuts to menu commands. Ignored while a modal, the delete
    /// confirmation, or a sealed document is up, and text-edit focus is passed to `take_shortcut`
    /// so typing is not hijacked.
    pub(crate) fn handle_global_shortcuts(&mut self, ui: &mut egui::Ui) {
        if self.document_ui_sealed()
            || self.show_delete_nodes_confirm.is_some()
            || ui.ctx().memory(|memory| memory.top_modal_layer().is_some())
        {
            return;
        }
        let text_focus = ui.ctx().text_edit_focused();
        if let Some(command) =
            ui.input_mut(|input| crate::app::menu_commands::take_shortcut(input, text_focus))
        {
            self.run_menu_command(ui.ctx(), command);
        }
    }

    /// Runs a menu command from either the menu or a shortcut, so both paths behave identically.
    pub(crate) fn run_menu_command(
        &mut self,
        ctx: &egui::Context,
        command: crate::app::menu_commands::MenuCommand,
    ) {
        use crate::app::menu_commands::MenuCommand;
        match command {
            MenuCommand::New => self.request_new_network(ctx),
            MenuCommand::Open => self.request_open_network(ctx, None),
            MenuCommand::Save => self.request_document_save(ctx, false),
            MenuCommand::SaveAs => self.request_document_save(ctx, true),
            MenuCommand::Undo => self.undo(ctx),
            MenuCommand::Redo => self.redo(ctx),
            MenuCommand::Search => self.open_find(None),
            MenuCommand::SelectAll => self.select_all_nodes(),
            MenuCommand::SelectWithinView => self.select_nodes_in_view(ctx),
            MenuCommand::Delete => {
                let ids: Vec<_> = self.selection.selected_nodes.iter().copied().collect();
                self.request_node_removal(&ids);
            }
        }
    }

    /// Opens the Node Editor companion guide from the Edit or Help menu.
    ///
    /// With no node editor open it first opens one on the first selected node (or the first
    /// node), so the guide has something to sit beside. When there is no node at all it opens
    /// the guide's documentation page instead.
    fn open_node_editor_guide(&mut self) {
        let target_node = self
            .selection
            .selected_nodes
            .iter()
            .copied()
            .next()
            .or_else(|| self.mesh.nodes().next().map(|n| n.id));
        if self.node_edit.editing_node.is_none()
            && self.node_edit.bulk_editing_nodes.is_none()
            && let Some(first) = target_node
        {
            self.open_node_editor(&[first]);
        }
        let node_editor_open =
            self.node_edit.editing_node.is_some() || self.node_edit.bulk_editing_nodes.is_some();
        self.guides
            .node_guide
            .sync(node_editor_open, self.guides.node_guide_auto_show);
        if node_editor_open {
            self.guides.node_guide.reopen(None);
        } else {
            crate::app::file_commands::spawn_open_documentation(
                crate::app::ui::companion_guide::NODE_EDITOR_GUIDE.documentation_route,
            );
        }
    }

    /// The top menu bar (File, Edit, View, Analysis, Settings, Tools, Help). Menu items route through `MenuCommand` /
    /// `FileCommand` so they share enablement and behavior with keyboard shortcuts.
    pub(crate) fn show_top_menu_bar(&mut self, ui: &mut egui::Ui) {
        let mut requested_interface_mode = None;
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::MenuBar),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let active_link_view = self.effective_link_view_mode();
                // --- Top Menu Bar ---
                egui::Panel::top("top_panel").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                if let Some(active)=&self.starter{
                    ui.strong(format!("{} · Synthetic · Offline",active.scenario.label())).on_hover_text("This is a fictional training area. Open another project or choose New Network to restore your data sources.");
                }
                let mut help = FileMenuHelp::default();
                let file_menu = ui.menu_button("File", |ui| {
                    use crate::app::menu_commands::MenuCommand as Command;
                    use crate::app::file_commands::FileCommand as File;
                    self.menu_command_button(ui, Command::New, "New Network", "Create an empty local network after handling unsaved work.", Some(&mut help));
                    self.menu_command_button(ui, Command::Open, "Open Network…", "Open a local network, a private admin file, or an online working file after handling unsaved work.", Some(&mut help));
                    let starters=ui.menu_button("Starter Scenarios",|ui|{
                        for scenario in ridgecast_engine::starter::Scenario::ALL{
                            if help.button(ui,scenario.label(),scenario.help(),(self.cache_directory_pending()||self.online_networks.blocks_transition()).then_some("Wait for the cache or online operation to finish.")){
                                self.request_document_transition(ui.ctx(),crate::app::network_document::DocumentTransition::Starter(scenario));
                                ui.close();
                            }
                        }
                        help.include(ui);
                    });
                    help.item(starters.response,"Explore a temporary offline project with generated terrain after handling unsaved work.",None);
                    if advanced
                        && help.button(ui, "Open Project Bundle…", "Extract a portable project, review its model assumptions, and open its network.", self.project_bundle.busy().then_some(BUNDLE_BUSY))
                    {
                        self.request_bundle_import(ui.ctx()); ui.close();
                    }
                    if help.button(ui, "Recover Unsaved Work…", "Review retained recovery drafts and retry failed discards.",
                        (!self.document_save.has_recovery_entries()).then_some("No recovery drafts are available. This becomes available when RidgeCast finds unsaved work from an interrupted session.")) {
                        self.document_save.show_recovery = true; ui.close();
                    }
                    ui.separator();
                    if self.is_online_network() {
                        self.menu_command_button(ui, Command::Save, "Save Working File", "Write this network and its pending edits to its existing file on this computer. Completed shared edits sync automatically when connected.", Some(&mut help));
                        self.menu_command_button(ui, Command::SaveAs, "Export Local Copy…", "Export a separate project without connection credentials. The online working file stays open.", Some(&mut help));
                    } else {
                        self.menu_command_button(ui, Command::Save, "Save", "Save the current network. Choose a file for an unsaved document.", Some(&mut help));
                        self.menu_command_button(ui, Command::SaveAs, "Save As…", "Save the current network to a chosen file.", Some(&mut help));
                    }
                    ui.separator();
                    let recent = ui.menu_button("Recent Networks", |ui| {
                        if self.recent_networks.is_empty() {
                            help.button(ui, "No Recent Networks", "", Some("Open or explicitly save a network file to add it to this list."));
                        } else {
                            let mut chosen = None;
                            for recent in &self.recent_networks {
                                let label = recent_network_label(recent, &self.recent_networks);
                                let path = recent.path();
                                let is_admin = crate::network_file::is_online_admin_path(path);
                                let busy = if is_admin { self.online_networks.is_busy() } else { self.online_networks.blocks_transition() };
                                if help.button(ui, &label, &path.display().to_string(), busy.then_some("Wait for the current online operation to finish before opening this network.")) {
                                    chosen = Some(path.to_path_buf());
                                    ui.close();
                                }
                            }
                            if let Some(path) = chosen { self.request_open_network(ui.ctx(), Some(path)); }
                        }
                        help.include(ui);
                    });
                    help.item(recent.response, "Open a recently used network after handling unsaved work.", None);
                    ui.separator();
                    ui.weak("Online networks");
                    self.show_online_file_menu(ui, &mut help);
                    ui.separator();
                    let import = ui.menu_button("Import", |ui| {
                        self.menu_file_button(ui, File::MergeNetwork, "Merge Network…", "Add sites and radio systems from another project. Keep local sites with matching inventory keys or matching unbound names.", Some(&mut help));
                        if advanced {
                            let importing = self.node_import.importing_nodes.load(std::sync::atomic::Ordering::Relaxed);
                            let blocked = self.is_online_network().then_some(IMPORT_REQUIRES_LOCAL)
                                .or(importing.then_some("Wait for the source import to finish, or cancel it in the import window."));
                            if help.button(ui, "Nodes from Online Sources…", "Configure sources and import nodes from a fresh download or cached data.", blocked) {
                                self.node_import.show_node_sources_window = true;
                                ui.close();
                            }
                        }
                        ui.separator();
                        self.menu_file_button(ui, File::RadioMobileUnits, "Radio Mobile Units (CSV)…", "Import Radio Mobile unit locations and radio parameters into this network.", Some(&mut help));
                        self.menu_file_button(ui, File::RadioMobileCoverage, "Legacy Site List…", "Import node locations from comma-separated name, latitude, longitude rows.", Some(&mut help));
                        ui.separator();
                        self.imports.file_import_group_target
                            .group_ids
                            .retain(|gid| self.mesh.groups.contains_key(gid));
                        let mut target_names: Vec<String> = self
                            .imports.file_import_group_target
                            .group_ids
                            .iter()
                            .filter_map(|gid| self.mesh.get_group(gid).map(|g| g.name.clone()))
                            .collect();
                        for part in self.imports.file_import_group_target.new_group_name.split(';') {
                            let trimmed = part.trim();
                            if !trimmed.is_empty()
                                && !target_names
                                    .iter()
                                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
                            {
                                target_names.push(trimmed.to_owned());
                            }
                        }
                        let group_summary = match target_names.len() {
                            0 => "Target Group for Imports: None".to_string(),
                            1 | 2 => {
                                format!("Target Group for Imports: {}", target_names.join(", "))
                            }
                            count => format!(
                                "Target Group for Imports: {}, {} (+{} more)",
                                target_names[0],
                                target_names[1],
                                count - 2
                            ),
                        };
                        let groups = crate::app::ui::enabled_group(ui,!self.is_online_network(),"Import group assignments are available for local networks. Save a local copy to edit them.", |ui| ui.menu_button(group_summary, |ui| {
                            let groups = self.mesh.available_groups();
                            if groups.is_empty() {
                                ui.weak("No existing groups defined yet.");
                            } else {
                                for group in &groups {
                                    let mut checked = self
                                        .imports.file_import_group_target
                                        .group_ids
                                        .iter()
                                        .any(|id| id == &group.id);
                                    ui.horizontal(|ui| {
                                        if let Some(color) = group.color {
                                            let (dot_rect, dot_resp) = ui.allocate_exact_size(
                                                egui::vec2(10.0, 10.0),
                                                egui::Sense::hover(),
                                            );
                                            ui.painter().circle_filled(
                                                dot_rect.center(),
                                                4.0,
                                                egui::Color32::from_rgba_unmultiplied(
                                                    color[0], color[1], color[2], color[3],
                                                ),
                                            );
                                            dot_resp.on_hover_text(format!(
                                                "Group color for \"{}\".",
                                                group.name
                                            ));
                                        }
                                        if ui
                                            .checkbox(&mut checked, &group.name)
                                            .on_hover_text(format!(
                                                "Automatically assign imported nodes from file imports to \"{}\".",
                                                group.name
                                            ))
                                            .changed()
                                        {
                                            if checked {
                                                if !self
                                                    .imports.file_import_group_target
                                                    .group_ids
                                                    .contains(&group.id)
                                                {
                                                    self.imports.file_import_group_target
                                                        .group_ids
                                                        .push(group.id.clone());
                                                }
                                            } else {
                                                self.imports.file_import_group_target
                                                    .group_ids
                                                    .retain(|id| id != &group.id);
                                            }
                                        }
                                    });
                                }
                                ui.separator();
                            }
                            ui.add(
                                egui::TextEdit::singleline(
                                    &mut self.imports.file_import_group_target.new_group_name,
                                )
                                .desired_width(180.0)
                                .hint_text("New group (; for multiple)"),
                            )
                            .on_hover_text("Optional new group name(s) to create and assign to imported nodes from Merge Network, Radio Mobile CSV, or Legacy Site List.");
                            if !self.imports.file_import_group_target.is_empty()
                                && ui
                                    .button("Clear Target Groups")
                                    .on_hover_text("Do not pre-assign imported nodes to any group.")
                                    .clicked()
                            {
                                self.imports.file_import_group_target.clear();
                            }
                            help.include(ui);
                        }));
                        help.item(groups.inner.response,
                            "Choose groups for new nodes from Merge Network, Radio Mobile Units CSV, and Legacy Site List imports.",
                            self.is_online_network().then_some("Target groups apply to local file imports. Open a local network, or use Export Local Copy and open the exported file."));
                        if advanced {
                            ui.separator();
                            if help.button(ui, "Vector Overlays (KML, GeoJSON, GPX)…", "Import KML, KMZ, GeoJSON, or GPX reference layers.",
                                self.vectors.import.busy().then_some("Finish the current vector import or close its file picker, then try again.")) {
                                self.import_vector_layers(ui.ctx(), None);
                                ui.close();
                            }
                            self.menu_file_button(ui, File::LegacyTerrain, "Legacy Terrain (.BIL)…", "Copy a legacy BIL terrain file into the terrain cache on a worker. A failed import is reported.", Some(&mut help));
                        }
                        help.include(ui);
                    });
                    help.item(import.response, "Add data to the current network.", None);
                    let export = ui.menu_button("Export", |ui| self.show_file_export_menu(ui, &mut help));
                    help.item(export.response, "Save a snapshot as a browser map or export links, coverage, GIS data, a project bundle, and analysis results.", None);
                    ui.separator();
                    if help.button(ui, "Quit", "Exit after handling unsaved work.", self.online_networks.blocks_transition().then_some("Wait for the current online operation to finish before quitting.")) {
                        self.request_quit(ui.ctx());
                        ui.close();
                    }
                    help.include(ui);
                });
                if !file_menu.response.enabled() {
                    let reason = if self.updates.installing {
                        "Wait for RidgeCast to finish installing the update."
                    } else if self.show_new_network_confirm {
                        "Choose what to do with unsaved work before using the File menu."
                    } else if self.network_document.loading {
                        "Wait for the current network to open before using the File menu."
                    } else if self.document_save.is_saving() || self.online_networks.is_saving() {
                        "Wait for the current save to finish before using the File menu."
                    } else {
                        "Finish or dismiss the current file dialog before using the File menu."
                    };
                    file_menu.response.on_disabled_hover_text(reason);
                } else if file_menu.inner.is_some() {
                    help.item(file_menu.response, "Create, open, save, share, import, export, and close network documents.", None);
                    help.show();
                } else {
                    file_menu.response.on_hover_text("Create, open, save, share, import, export, and close network documents.");
                }
                ui.menu_button("Edit", |ui| {
                    use crate::app::menu_commands::MenuCommand as Command;
                    self.menu_command_button(ui, Command::Undo, "Undo", "Undo the most recent network edit.", None);
                    self.menu_command_button(ui, Command::Redo, "Redo", "Redo the most recently undone network edit.", None);
                    ui.separator();
                    if ui.add_enabled(self.can_edit_shared_nodes(), egui::Button::new("Add Node at Coordinates…")).on_hover_text("Create one node from latitude and longitude.").on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK).clicked() { self.add_node.show_add_node_dialog = true; ui.close(); }
                    if self.is_online_network() {
                        let blocked = self.online_local_import_blocker();
                        if ui.add_enabled(blocked.is_none(), egui::Button::new("Bulk Add Nodes by Coordinates…"))
                            .on_hover_text("Preview and add sites that use existing shared radio systems and groups.")
                            .on_disabled_hover_text(blocked.unwrap_or_default()).clicked()
                        {
                            self.request_online_local_import(ui.ctx());
                            ui.close();
                        }
                    } else if ui.button("Bulk Add Nodes by Coordinates…").on_hover_text("Extract multiple configured nodes from pasted text or tables.").clicked() { self.bulk_add.show_bulk_add_nodes_dialog = true; ui.close(); }
                    if ui.add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Radio Systems Manager")).on_hover_text("Manage shared RF profiles used by network nodes.").on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG).clicked() { self.show_systems_manager = true; ui.close(); }
                    if ui.add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Node Groups Manager…")).on_hover_text("Create, rename, color, filter, batch-toggle, or delete node groups.").on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG).clicked() { self.groups.show_node_groups_window = true; ui.close(); }
                    ui.separator();
                    self.menu_command_button(ui, Command::SelectAll, "Select All Non-Hidden Nodes", "Replace the selection with every non-hidden network node across the whole network, including disabled nodes and nodes outside the map view.", None);
                    self.menu_command_button(ui, Command::SelectWithinView, "Select Non-Hidden Nodes in Map View", "Replace the selection with non-hidden network nodes inside the viewport, including disabled nodes. A loading 3D view retains the current selection.", None);
                    self.menu_command_button(ui, Command::Delete, "Delete Selected Nodes", "Remove the selected nodes and their links. Multiple nodes require confirmation; the change can be undone.", None);
                    ui.separator();
                    self.menu_command_button(ui, Command::Search, "Find…", "Omni-search nodes, callsigns, coordinates, mountain peaks, counties, and addresses.", None);
                    if ui.button("Find Mountain Peaks…").on_hover_text("Search named U.S. summits, nearest to your network nodes first.").clicked() {
                        self.open_find(Some(crate::app::amateur_ui::FindScope::Peaks));
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .button("Node Editor Guide")
                        .on_hover_text(
                            "Open the companion guide for configuring radio parameters and site overrides.",
                        )
                        .clicked()
                    {
                        self.open_node_editor_guide();
                        ui.close();
                    }
                }).response.on_hover_text("Edit network nodes, manage selection, undo changes, and search.");
                ui.menu_button("View", |ui| {
                    self.show_map_dimension_control(ui, true);
                    ui.separator();
                    ui.menu_button("Links", |ui| {
                        let map_is_basic = self.surface_level(crate::app::UiSurface::MapViewport).is_basic();
                        if advanced && map_is_basic {
                            ui.small("Fortuity and Connectivity Potential selections are saved for an Advanced map. The Basic map uses Fade Margin for either choice.");
                        }

                        if ui
                            .selectable_label(
                                active_link_view == LinkViewMode::FadeMargin,
                                "Fade Margin",
                            )
                            .on_hover_text(
                                "Color links by received-signal margin above the effective noise floor.",
                            )
                            .clicked()
                        {
                            self.link_view_mode = LinkViewMode::FadeMargin;
                            ui.close();
                        }
                        if ui
                            .selectable_label(
                                active_link_view == LinkViewMode::Distance,
                                "Distance",
                            )
                            .on_hover_text(
                                "Color links by their geographic distance to make long and short paths easy to compare.",
                            )
                            .clicked()
                        {
                            self.link_view_mode = LinkViewMode::Distance;
                            ui.close();
                        }
                        if advanced {
                            if ui
                                .selectable_label(
                                    self.link_view_mode == LinkViewMode::Fortuity,
                                    "Long and Strong (Fortuity)",
                                )
                                .on_hover_text(
                                    "Emphasize links that are both long and strong. Scores multiply normalized distance and fade margin, each clamped to 0–1. Adjust references, colors, and filters in Link View Settings.",
                                )
                                .clicked()
                            {
                                self.link_view_mode = LinkViewMode::Fortuity;
                                ui.close();
                            }
                            if ui.selectable_label(self.link_view_mode == LinkViewMode::ConnectivityPotential, "Connectivity Potential")
                                .on_hover_text("Rank links by recursive connectivity on both sides. Cycle-safe breadth-first searches split shared neighborhoods and favor balanced support; direct 100-link hubs outrank an isolated pair. Analysis runs in the background. Adjust hop discount, palette and filters in Link View Settings.")
                                .clicked() {
                                self.link_view_mode = LinkViewMode::ConnectivityPotential;
                                ui.close();
                            }
                        }
                        if ui
                            .selectable_label(
                                active_link_view == LinkViewMode::Hidden,
                                "Hidden",
                            )
                            .on_hover_text(
                                "Hide calculated network links while leaving nodes and other map layers visible.",
                            )
                            .clicked()
                        {
                            self.link_view_mode = LinkViewMode::Hidden;
                            ui.close();
                        }
                        if advanced {
                            ui.separator();
                            if ui.button("Link View Settings…")
                                .on_hover_text("Adjust link colors and display filters for every mode, with live color samples. Opens with only the current mode expanded; changes apply immediately to the map and image exports.")
                                .clicked()
                            {
                                self.link_display.window_open = true;
                                self.link_display.reset_sections = true;
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "Choose how calculated links are colored, emphasized, or hidden.",
                    );

                    ui.menu_button("Node Labels", |ui| {
                        if ui
                            .selectable_label(
                                self.node_name_view == NodeNameView::FullNames,
                                "Full Names",
                            )
                            .on_hover_text(
                                "Label every node with its full configured display name.",
                            )
                            .clicked()
                        {
                            self.node_name_view = NodeNameView::FullNames;
                            ui.close();
                        }
                        if ui
                            .selectable_label(
                                self.node_name_view == NodeNameView::ShortNames,
                                "Short Names",
                            )
                            .on_hover_text(
                                "Label nodes with their configured short names to reduce map clutter.",
                            )
                            .clicked()
                        {
                            self.node_name_view = NodeNameView::ShortNames;
                            ui.close();
                        }
                        if ui
                            .selectable_label(
                                self.node_name_view == NodeNameView::IconOnly,
                                "Icon Only",
                            )
                            .on_hover_text(
                                "Hide node-name labels and draw only the node icons.",
                            )
                            .clicked()
                        {
                            self.node_name_view = NodeNameView::IconOnly;
                            ui.close();
                        }
                    }).response.on_hover_text("Choose full names, short names, or icons without labels.");
                    if advanced {
                    ui.menu_button("Node Colors", |ui| {
                        // Best Unit coverage owns the node-icon colors while it is active, so
                        // the icon-color choices gray out. The selection itself is left alone
                        // and takes effect again as soon as another merge mode is chosen.
                        let best_unit_owns_icons =
                            self.effective_coverage_merge_mode() == CoverageMergeMode::BestUnit || self.effective_coverage_merge_mode() == CoverageMergeMode::UniqueCoverage;
                        const BEST_UNIT_ICON_HOVER: &str =
                            "Best Unit and Unique Coverage modes are coloring node icons by their coverage color. Choose another coverage merge mode to use this view.";
                        ui.add_enabled_ui(!best_unit_owns_icons, |ui| {
                            if ui
                                .selectable_label(
                                    self.node_icon_view == NodeIconView::ConnectivityHealth,
                                    "Connectivity Health",
                                )
                                .on_hover_text(
                                    "Color node icons by how well each node is connected to the current network.",
                                )
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked()
                            {
                                self.node_icon_view = NodeIconView::ConnectivityHealth;
                                ui.close();
                            }
                            if ui.selectable_label(self.node_icon_view == NodeIconView::HarmonicConnectivity, "Harmonic Connectivity")
                                .on_hover_text("Color nodes by sum of 1 / shortest hop count to every other reachable node. Each node counts once; unreachable nodes contribute zero. Two-way viable links connect enabled, non-hidden radios. Broad nearby connectivity scores highly; distant chain ends score lower. A topology opportunity measure; compare area/population Site Scores separately. Also available as a Network list sort.")
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked() {
                                self.node_icon_view = NodeIconView::HarmonicConnectivity;
                                ui.close();
                            }
                            if ui
                                .selectable_label(
                                    self.node_icon_view == NodeIconView::SiteFinderNetwork,
                                    "Site Score (All Nodes)",
                                )
                                .on_hover_text(
                                    "Color node icons by their relative Site Finder score ranked across all nodes in the network.",
                                )
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked()
                            {
                                self.node_icon_view = NodeIconView::SiteFinderNetwork;
                                ui.close();
                            }
                            if ui
                                .selectable_label(
                                    self.node_icon_view == NodeIconView::SiteFinderVisible,
                                    "Site Score (Visible Nodes)",
                                )
                                .on_hover_text(
                                    "Color node icons by their relative Site Finder score ranked only against nodes currently visible in the map viewport.",
                                )
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked()
                            {
                                self.node_icon_view = NodeIconView::SiteFinderVisible;
                                ui.close();
                            }
                            if ui
                                .selectable_label(
                                    self.node_icon_view == NodeIconView::SiteFinderPopulation,
                                    "Site Score (Population Weighted)",
                                )
                                .on_hover_text(
                                    "Color node icons by their Site Finder score weighted by WorldPop population density.",
                                )
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked()
                            {
                                self.node_icon_view = NodeIconView::SiteFinderPopulation;
                                ui.close();
                            }
                            if ui
                                .selectable_label(
                                    self.node_icon_view == NodeIconView::HopDistance,
                                    "Hop Distance from Selected Node",
                                )
                                .on_hover_text(
                                    "Color each reachable node by its fewest viable directed hops from the one selected node.",
                                )
                                .on_disabled_hover_text(BEST_UNIT_ICON_HOVER)
                                .clicked()
                            {
                                self.node_icon_view = NodeIconView::HopDistance;
                                ui.close();
                            }
                        });
                        {
                            ui.separator();
                            if ui
                                .button("Coverage Owner Colors")
                                .on_hover_text(
                                    "Edit owner colors for Best Unit and Unique Coverage, including their node icons.",
                                )
                                .clicked()
                            {
                                self.coverage_display.show_best_unit_palette_window = true;
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "Choose node-icon colors; coverage owner modes temporarily override these choices.",
                    );

                    if ui
                        .selectable_label(self.view_mode == ViewMode::Global, "Normal Network View")
                        .on_hover_text(
                            "Show the normal network map without an analytical node overlay.",
                        )
                        .clicked()
                    {
                        self.view_mode = ViewMode::Global;
                        ui.close();
                    }
                    if ui
                        .selectable_label(
                            self.view_mode == ViewMode::Vulnerability,
                            "Connection Weakness Overlay",
                        )
                        .on_hover_text(
                            "Highlight nodes with few or weak incoming and outgoing links. Use Analysis → Network Health → Critical Nodes for topology bottlenecks.",
                        )
                        .clicked()
                    {
                        self.view_mode = ViewMode::Vulnerability;
                        // Health is cached per node; entering the overlay must not show stale scores.
                        self.invalidate_node_health();
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .checkbox(
                            &mut self.graph_display.show_independent_paths,
                            "Independent Paths for Two Selected Nodes",
                        )
                        .on_hover_text(
                            "With exactly two nodes selected, draw up to three routes between \
                             them that share no intermediate node: the best solid yellow, \
                             alternates dashed. The node you selected first is the source. \
                             Right-click two nodes to pin a pair regardless of selection.",
                        )
                        .changed()
                    {
                        self.save_map_settings();
                    }
                    }
                    ui.separator();
                    self.show_fit_view_items(ui);
                    ui.separator();
                    if ui
                        .button("Main Viewport Guide")
                        .on_hover_text(
                            "Open the companion guide for map navigation, selection, and shortcuts.",
                        )
                        .clicked()
                    {
                        self.guides.map_guide.reopen(None);
                        ui.close();
                    }
                }).response.on_hover_text("Change map labels, colors, overlays, and framing.");
                if advanced {
                    ui.menu_button("Analysis", |ui| {
                        let experimental = self.experimental_enabled();
                        if experimental && ui.button("Channel & Tone Planner…").on_hover_text("Compare channel assignments, lock fixed radios and preview conflict reduction.").clicked(){self.channel_planner.open=true;ui.close();}
                        if experimental && ui.button("Optimize Network Sites…").on_hover_text("Compare new site combinations for coverage, cost and resilience using cached terrain.").clicked(){self.portfolios.open=true;ui.close();}
                        self.show_analysis_menu(ui);
                    }).response.on_hover_text("Recalculate results and analyze network health, routes, service, and site planning.");
                }
                ui.menu_button("Settings", |ui| {
                    if self.experimental_enabled()
                        && ui
                            .checkbox(
                                &mut self.interface_preferences.adaptive_coverage_range,
                                "Adaptive Coverage Range (experimental)",
                            )
                            .on_hover_text("On full RF coverage runs, expand each site's evaluation circle when at least 80% of its hexes have coverage. Larger circles may need more terrain data and calculation time.")
                            .changed()
                    {
                        self.save_interface_preferences();
                    }
                    if ui
                        .button("Application Preferences")
                        .on_hover_text("Configure application-wide settings such as display units and interface mode.")
                        .clicked()
                    {
                        self.show_settings_window = true;
                        ui.close();
                    }
                    if advanced
                        && ui.button("Performance & Calibration…").on_hover_text("Benchmark CPU/GPU propagation and complete LiDAR preparation on this computer. View running calculations if benchmarking is temporarily unavailable.").clicked()
                    {
                        self.show_performance_window = true;
                        ui.close();
                    }
                    ui.separator();
                    ui.weak("Current Network");
                    if ui
                        .button("Fade Margin Settings")
                        .on_hover_text(
                            "Configure link visibility and the SNR color bands used by links and coverage.",
                        )
                        .clicked()
                    {
                        self.radio_settings.show_fade_margin_window = true;
                        ui.close();
                    }
                    if ui
                        .add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Network Frequency…"))
                        .on_disabled_hover_text("Open the shared network as its administrator or publisher to change its frequency.")
                        .on_hover_text(
                            "Set the operating frequency used by network-wide link and coverage propagation calculations.",
                        )
                        .clicked()
                    {
                        self.radio_settings.show_network_frequency_window = true;
                        ui.close();
                    }
                    if advanced {
                        if ui
                            .button("Ambient Noise Settings")
                            .on_hover_text(
                                "Open the Ambient Noise Settings window to tune environmental noise models (ITU-R P.372), \
                                 unlicensed in-band traffic occupancy seeds, adjacent-band receiver desensitization, \
                                 and population density blending for this network.",
                            )
                            .clicked()
                        {
                            self.radio_settings.show_ambient_noise_window = true;
                            ui.close();
                        }
                        ui.separator();
                        ui.weak("Data Sources");
                        if ui
                            .button("Terrain & Geodata Settings")
                            .on_hover_text("Configure terrain data sources and disk budgets.")
                            .clicked()
                        {
                            self.layers.show_terrain_settings_window = true;
                            ui.close();
                        }
                        if ui
                            .button("Land Cover Settings")
                            .on_hover_text("Configure land cover data sources and their effects on propagation.")
                            .clicked()
                        {
                            self.layers.show_land_cover_settings = true;
                            ui.close();
                        }
                        if ui.button("Local Terrain and Surface Sources").on_hover_text("Register local terrain and surface datasets without importing network nodes.").clicked() { self.local_data.open = true; ui.close(); }
                        ui.separator();
                        ui.weak("Display");
                        if ui
                            .button("Coverage Owner Colors")
                            .on_hover_text(
                                "Edit owner colors for Best Unit and Unique Coverage, including their node icons.",
                            )
                            .clicked()
                        {
                            self.coverage_display.show_best_unit_palette_window = true;
                            ui.close();
                        }
                    }
                    ui.separator();
                    ui.weak("Application Operation");
                    let mut offline = self.terrain_manager.download_control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline;
                    if ui
                        .add_enabled(self.starter.is_none(),egui::Checkbox::new(&mut offline, "Work Offline")).on_disabled_hover_text("Starter scenarios stay offline. Choose New Network or open another project to leave.")
                        .on_hover_text(
                            "Prevent new data requests, including basemap tiles and geocoding. \
                             Tracked downloads pause at their next checkpoint. Cached data stays available.",
                        )
                        .changed()
                    {
                        self.set_work_offline(offline);
                    }
                    if !advanced {
                        let busy = self.link_run.is_calculating || self.coverage_run.is_calculating_coverage;
                        let has_links = self.mesh.nodes().any(|node| node.enabled && !node.hidden);
                        let has_coverage = self.mesh.nodes().any(|node| {
                            node.enabled
                                && !node.hidden
                                && node.node_type != crate::graph::models::NodeType::Marker
                        });
                        if ui
                            .add_enabled(
                                !busy && (has_links || has_coverage),
                                egui::Button::new("Recalculate All Links & Coverage"),
                            )
                            .on_hover_text("Recalculate all network links and coverage for every enabled, non-hidden radio node, regardless of selection.")
                            .on_disabled_hover_text(if busy {
                                "Wait for the current calculation to finish."
                            } else {
                                "Add an enabled, non-hidden node with a radio for coverage calculations."
                            })
                            .clicked()
                        {
                            if has_links {
                                self.trigger_recalculation(ui.ctx(), None);
                            }
                            if has_coverage {
                                self.trigger_coverage_for_all(ui.ctx());
                            }
                            self.show_calculation_dialog = true;
                            ui.close();
                        }
                    }
                    if advanced {
                        ui.separator();
                        let mut use_gpu = self.use_gpu_acceleration;
                        if ui
                            .add_enabled(self.radio_settings.propagation_settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice, egui::Checkbox::new(&mut use_gpu, "Use Real-Time GPU Drag Preview"))
                            .on_hover_text(
                                "Use the fast legacy GPU approximation while dragging nodes. It is available only with ITM; other propagation models use their CPU paths.",
                            )
                            .on_disabled_hover_text("GPU drag preview is available only with ITM. Choose ITM in Application Preferences → Propagation.")
                            .changed()
                        {
                            self.use_gpu_acceleration = use_gpu;
                            // Adapter/device setup is slow, so it runs on a worker and the engine arrives
                            // later on `gpu_engine_rx`; drags use the CPU path until then.
                            if use_gpu && self.gpu_engine.is_none() && self.gpu_engine_rx.is_none() {
                                let (gpu_tx, gpu_rx) = std::sync::mpsc::channel();
                                crate::engine::gpu::GpuEngine::spawn_initialization(gpu_tx);
                                self.gpu_engine_rx = Some(gpu_rx);
                            }
                        }
                    }
                }).response.on_hover_text("Configure application preferences, current-network parameters, and offline operation.");
                if advanced {
                    ui.menu_button("Tools", |ui| {
                        if ui.button("Benchmark this computer…").on_hover_text("Open Performance & Calibration to compare CPU/GPU propagation and LiDAR preparation. Active calculations are named in the benchmark window.").clicked() { self.show_performance_window = true; ui.close(); }
                        if ui.button("Prepare Data for Offline Calculations…").on_hover_text("Check cached data for selected links, coverage, or a Site Finder scan, then prepare chosen requirements.").clicked() { self.task_readiness.open = true; ui.close(); }
                        if ui.button("FCC Amateur Licenses").on_hover_text("Download and filter the FCC amateur license database.").clicked() { self.amateur.show_window = true; ui.close(); }
                        ui.separator();
                        let mut active = self.tile_manager.active;
                        if ui.checkbox(&mut active, "Tile Manager Mode").on_hover_text(crate::app::ui::tile_manager::MODE_HELP).changed() {
                            self.set_tile_manager_mode(active, ui.ctx()); ui.close();
                        }
                    }).response.on_hover_text("Prepare offline data, manage FCC records, and enter or leave Tile Manager mode.");
                }
                ui.menu_button("Help", |ui| {
                    use crate::app::file_commands::FileCommand as File;
                    self.menu_file_button(ui, File::UserGuide, "User Guide", "Open the bundled documentation index in your default viewer.", None);
                    self.menu_file_button(ui, File::GettingStarted, "Getting Started", "Open the first-network tutorial in your default viewer.", None);
                    self.menu_file_button(ui, File::Glossary, "Glossary", "Open definitions of radio and network-planning terms.", None);
                    if ui
                        .button("Main Viewport Guide")
                        .on_hover_text(
                            "Open the companion guide for map navigation, selection, and shortcuts.",
                        )
                        .clicked()
                    {
                        self.guides.map_guide.reopen(None);
                        ui.close();
                    }
                    if ui
                        .button("Node Editor Guide")
                        .on_hover_text(
                            "Open the companion guide for configuring radio parameters and site overrides.",
                        )
                        .clicked()
                    {
                        self.open_node_editor_guide();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Check for Updates").on_hover_text("Open opt-in signed release discovery and explicit installation controls; Work Offline disables network requests.").clicked() { self.updates.open = true; ui.close(); }
                    if ui.button("About RidgeCast").on_hover_text("View the version and build information.").clicked() { self.show_about_window = true; ui.close(); }
                }).response.on_hover_text("Open documentation, check for updates, and view application information.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(mode) = super::interface_level::mode_segmented_toggle(
                        ui,
                        self.interface_preferences.mode,
                    ) {
                        requested_interface_mode = Some(mode);
                    }
                });
            });
        });
            },
        );
        if let Some(mode) = requested_interface_mode {
            self.set_interface_mode(mode, ui.ctx());
        }
    }

    /// Warns when node ids are nearly exhausted (within 10,000 of `u32::MAX`) and offers to
    /// renumber them. Does nothing until then or after the warning is dismissed.
    pub(crate) fn show_compaction_warning(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            return;
        }
        if self.mesh.next_node_id < u32::MAX - 10000 || self.compaction_warning_dismissed {
            return;
        }

        let mut is_open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Node ID Limit Approaching")
                .default_width(520.0)
                .open(&mut is_open)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .collapsible(false)
                .resizable(false),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label(
                    egui::RichText::new("The network is running out of unique Node IDs.")
                        .color(egui::Color32::RED)
                        .strong()
                );
                ui.label("This can happen if you have imported or deleted tens of thousands of nodes over the lifetime of this network file.");
                ui.label("Please compact the IDs to ensure new nodes can be added.");

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui
                        .button("Compact Now")
                        .on_hover_text("Renumber internal node IDs sequentially to free up key space")
                        .clicked()
                    {
                        self.compact_node_ids();
                    }
                });
            });
        });
        if !is_open {
            self.compaction_warning_dismissed = true;
        }
    }
}

#[cfg(test)]
mod tests;
