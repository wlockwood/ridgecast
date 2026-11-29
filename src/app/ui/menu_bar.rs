//! Top-level menus and their lightweight dialogs.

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
    epoch: u64,
    authored_revision: u64,
    topology_revision: u64,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Result<PreparedBulkAdd, String>>,
}

impl Drop for BulkSubmit {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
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
            MenuCommand::Undo => self.network_history_blocker(self.undo_stack.last()).or(self
                .undo_stack
                .is_empty()
                .then_some("No network edit is available to undo.")),
            MenuCommand::Redo => self.network_history_blocker(self.redo_stack.last()).or(self
                .redo_stack
                .is_empty()
                .then_some("No undone network edit is available to redo.")),
            MenuCommand::Delete if !self.can_edit_shared_nodes() => {
                Some(super::windows::VIEW_ONLY_NETWORK)
            }
            MenuCommand::Delete if self.selected_nodes.is_empty() => {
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
            self.show_gis_export_dialog = true;
            ui.close();
        }
        if help.button(ui, "Project Bundle…",
            "Package the network, custom map layers, and calculation settings. Recipients can open the bundle from File in Advanced mode.", self.project_bundle.busy().then_some(BUNDLE_BUSY))
        {
            self.export_project_bundle(ui.ctx());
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
            self.show_site_finder_window = true;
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
            MenuCommand::Search => {
                self.amateur.show_search_window = true;
                self.amateur.focus_search = true;
            }
            MenuCommand::SelectAll => self.select_all_nodes(),
            MenuCommand::SelectWithinView => self.select_nodes_in_view(),
            MenuCommand::Delete => {
                let ids: Vec<_> = self.selected_nodes.iter().copied().collect();
                self.request_node_removal(&ids);
            }
        }
    }

    /// The "Add Node" window: a single node from typed or pasted coordinates, recorded as one
    /// undoable command. Parse errors surface in the error dialog and leave the window open.
    pub(crate) fn show_add_node_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_nodes() {
            self.show_add_node_dialog = false;
            self.clipboard_tasks.cancel_add_node_paste();
            return;
        }
        if !self.show_add_node_dialog {
            return;
        }
        if let Some(reply) = self
            .clipboard_tasks
            .poll_add_node_paste(&self.add_node_lat, &self.add_node_lon)
        {
            match reply {
                Ok((lat, lon)) => {
                    self.add_node_lat = lat.to_string();
                    self.add_node_lon = lon.to_string();
                }
                Err(error) => self.error_dialog = Some(error),
            }
        }
        let mut is_open = true;
        let mut add_node = None;
        window_layout::fit_to_contents(
            egui::Window::new("Add Node")
                .open(&mut is_open)
                .default_width(360.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Latitude:");
                    ui.text_edit_singleline(&mut self.add_node_lat)
                        .on_hover_text("Latitude in decimal degrees, degrees/minutes, or DMS (e.g. 45°57'10\"N). Use S or a minus sign for south. Paste a full pair here when Longitude is empty.");
                });
                ui.horizontal(|ui| {
                    ui.label("Longitude:");
                    ui.text_edit_singleline(&mut self.add_node_lon)
                        .on_hover_text("Longitude in decimal degrees, degrees/minutes, or DMS (e.g. 123°56'19\"W). Use W or a minus sign for west.");
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!self.clipboard_tasks.add_node_paste_pending(), egui::Button::new("Paste"))
                        .on_hover_text("Paste coordinates from clipboard (latitude, longitude)")
                        .on_disabled_hover_text("Reading coordinates from the clipboard…")
                        .clicked()
                    {
                        self.clipboard_tasks.start_add_node_paste((self.add_node_lat.clone(), self.add_node_lon.clone()), ui.ctx());
                    }
                    if ui
                        .button("Add")
                        .on_hover_text("Add and select a new node, then center the map with nearby geographic context")
                        .clicked()
                    {
                        match super::coordinates::parse_dialog_coordinates(
                            &self.add_node_lat,
                            &self.add_node_lon,
                        ) {
                            Ok((lat, lon)) => {
                                let Some(id) = self.allocate_node_id_for_edit() else { return };
                                let count = self.mesh.node_count() + 1;
                                let name = format!("Node {}", count);
                                let node = crate::graph::models::NodeProfile {
                                    id,
                                    name,
                                    shortname: None,
                                    lat,
                                    lon,
                                    coverage_range_m: None,
                                    coverage_resolution_m: self.coverage_hex_resolution_m,
                                    coverage_angular_resolution_deg: self
                                        .coverage_angular_resolution_deg,
                                    ..Default::default()
                                };
                                add_node = Some(node);
                            }
                            Err(err) => {
                                self.error_dialog = Some(err);
                            }
                        }
                    }
                });
            });
        });
        if let Some(node) = add_node {
            self.clipboard_tasks.cancel_add_node_paste();
            self.mesh.add_node(node.clone());
            self.focus_added_nodes(std::slice::from_ref(&node));
            self.push_command(NetworkCommand::NodeAdded(node));
            self.show_add_node_dialog = false;
            self.add_node_lat.clear();
            self.add_node_lon.clear();
        } else if !is_open {
            self.clipboard_tasks.cancel_add_node_paste();
            self.show_add_node_dialog = false;
            self.add_node_lat.clear();
            self.add_node_lon.clear();
        }
    }

    fn clear_bulk_add_input(&mut self, ctx: &egui::Context) {
        let old = std::mem::take(&mut self.bulk_add_text);
        if old.len() > OFF_THREAD_DROP_BYTES {
            std::thread::spawn(move || drop(old));
        }
        self.bulk_add_table.columns.clear();
        self.bulk_add_columns_source = None;
        reset_text_edit_state(ctx, egui::Id::new("bulk_add_data_edit"));
        self.bulk_add_manager.clear_for_text_reset();
        self.bulk_add_manager.text_rev += 1;
        self.bulk_add_manager.pattern_rev += 1;
    }

    /// Bulk-add parsing runs on a worker, keyed by the current input revisions. Add waits for the
    /// current preview and creates all nodes as one undoable command.
    pub(crate) fn show_bulk_add_nodes_dialog(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.show_bulk_add_nodes_dialog = false;
            self.bulk_add_submit = None;
            return;
        }
        if !self.show_bulk_add_nodes_dialog {
            return;
        }
        if self.bulk_add_submit.is_some() {
            self.show_bulk_add_progress(ui.ctx());
            return;
        }
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::BulkAdd),
            || {
                let mut is_open = true;
                let mut add_clicked = false;
                let mut ready_nodes: Option<std::sync::Arc<super::BulkParseResult>> = None;
                let footer_state = std::cell::RefCell::new(None::<(String, bool, &'static str)>);
                let ctx = ui.ctx().clone();
                // Stable ids so pickers can restore the caret or clear stale editor state.
                let data_edit_id = egui::Id::new("bulk_add_data_edit");
                let pattern_id = egui::Id::new("bulk_add_pattern_edit");
                let regex_id = egui::Id::new("bulk_add_regex_edit");

                if let Some(result) = self.bulk_add_manager.poll_clipboard_paste() {
                    match result {
                        Ok(text) => {
                            let old = std::mem::replace(&mut self.bulk_add_text, text);
                            if old.len() > OFF_THREAD_DROP_BYTES {
                                std::thread::spawn(move || drop(old));
                            }
                            self.bulk_add_table.columns.clear();
                            self.bulk_add_columns_source = None;
                            self.bulk_add_manager.column_cache.clear();
                            self.bulk_add_manager.input_summary.clear();
                            reset_text_edit_state(&ctx, data_edit_id);
                            self.bulk_add_manager.text_rev += 1;
                            self.bulk_add_manager.pattern_rev += 1;
                        }
                        Err(error) => self.error_dialog = Some(error),
                    }
                }

                let max_width = (ctx.content_rect().width() - 32.0).max(480.0);
                window_layout::fit_to_contents(
            egui::Window::new("Bulk Add Nodes by Coordinates")
                .open(&mut is_open)
                .min_width(480.0)
                .default_width(680.0)
                .max_width(max_width)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    crate::app::ui::tool_guides::button(
                        ui,
                        crate::app::ui::tool_guides::ToolGuide::BulkAdd,
                    );
                    ui.add_space(4.0);

                    let summary = self
                        .bulk_add_manager
                        .input_summary
                        .get(&self.bulk_add_text, self.bulk_add_manager.text_rev)
                        .clone();
                    let cached_line_count = self
                        .bulk_add_manager
                        .cached_result()
                        .map(|r| r.input_line_count)
                        .filter(|&n| n > 0);
                    let input_header_label = if self.bulk_add_text.is_empty() {
                        "Input Data".to_string()
                    } else {
                        let size_str = format_byte_size(summary.byte_len);
                        match summary.exact_line_count.or(cached_line_count) {
                            Some(lines) => format!("Input Data ({lines} lines, {size_str})"),
                            None => format!("Input Data ({size_str})"),
                        }
                    };

                    let mut clear_clicked = false;
                    let input_header = egui::CollapsingHeader::new(input_header_label)
                        .id_salt("bulk_add_section_input")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.bulk_add_manager.clipboard_pending(),
                                        egui::Button::new("Paste from Clipboard"),
                                    )
                                    .on_hover_text("Paste clipboard text into the data area")
                                    .on_disabled_hover_text("Reading clipboard…")
                                    .clicked()
                                {
                                    self.bulk_add_manager.request_clipboard_paste(&ctx);
                                }
                                if ui
                                    .add_enabled(
                                        !self.bulk_add_text.is_empty(),
                                        egui::Button::new("Clear"),
                                    )
                                    .on_hover_text("Clear input data and reset column mappings")
                                    .on_disabled_hover_text("Input data is already empty.")
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                            ui.add_space(4.0);

                            if !summary.is_large {
                                egui::ScrollArea::vertical()
                                    .id_salt("bulk_add_data")
                                    .max_height(150.0)
                                    .show(ui, |ui| {
                                        if ui
                                            .add(
                                                egui::TextEdit::multiline(&mut self.bulk_add_text)
                                                    .id(data_edit_id)
                                                    .font(egui::TextStyle::Monospace)
                                                    .desired_rows(6)
                                                    .desired_width(f32::INFINITY)
                                                    .hint_text(
                                                        "Paste CSV/TSV rows, coordinate pairs, JSON, or logs…",
                                                    ),
                                            )
                                            .on_hover_text(
                                                "Paste spreadsheet rows, coordinates, or text containing site data.",
                                            )
                                            .changed()
                                        {
                                            self.bulk_add_manager.text_rev += 1;
                                            if self.bulk_add_text.len()
                                                > crate::app::bulk_parse::INLINE_EDIT_MAX_BYTES
                                            {
                                                reset_text_edit_state(&ctx, data_edit_id);
                                            }
                                        }
                                    });
                            } else {
                                render_bulk_large_preview(ui, &summary, cached_line_count);
                            }

                            if self.bulk_add_mode != BulkAddMode::TableColumns
                                && let Some(delim) = summary.suggested_table_delimiter
                            {
                                ui.add_space(2.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.weak(format!(
                                        "Detected a {}-separated table with headers.",
                                        delim.label().to_ascii_lowercase()
                                    ));
                                    if ui
                                        .small_button("Switch to Table Columns")
                                        .on_hover_text(
                                            "Map spreadsheet columns directly to node fields and custom attributes.",
                                        )
                                        .clicked()
                                    {
                                        self.bulk_add_mode = BulkAddMode::TableColumns;
                                        self.bulk_add_table.delimiter = delim;
                                        self.bulk_add_columns_source = None;
                                        self.bulk_add_manager.pattern_rev += 1;
                                    }
                                });
                            }
                        });
                    input_header.header_response.on_hover_text(
                        "Paste or inspect coordinates, spreadsheets, logs, or JSON to import.",
                    );
                    if clear_clicked {
                        self.clear_bulk_add_input(&ctx);
                    }

                    let parsing_header_label = match self.bulk_add_mode {
                        BulkAddMode::TableColumns => "Parsing — Table Columns",
                        BulkAddMode::TagPattern => "Parsing — Tag Pattern",
                        BulkAddMode::Regex => "Parsing — Regex",
                    };
                    let parsing_header = egui::CollapsingHeader::new(parsing_header_label)
                        .id_salt("bulk_add_section_parsing")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Import using");
                                let table_btn = ui
                                    .selectable_value(
                                        &mut self.bulk_add_mode,
                                        BulkAddMode::TableColumns,
                                        "Table Columns",
                                    )
                                    .on_hover_text(
                                        "Map spreadsheet columns to node settings or custom attributes.",
                                    );
                                let tag_btn = ui
                                    .selectable_value(
                                        &mut self.bulk_add_mode,
                                        BulkAddMode::TagPattern,
                                        "Tag Pattern",
                                    )
                                    .on_hover_text(
                                        "Match lines or blocks using $tag placeholders such as $name, $lat, $lon.",
                                    );
                                let regex_btn = ui
                                    .selectable_value(
                                        &mut self.bulk_add_mode,
                                        BulkAddMode::Regex,
                                        "Regex",
                                    )
                                    .on_hover_text(
                                        "Match records using a Rust regular expression with named (?<lat>...) or positional capture groups.",
                                    );
                                if table_btn.changed() || tag_btn.changed() || regex_btn.changed() {
                                    self.bulk_add_manager.pattern_rev += 1;
                                }
                            });
                            ui.add_space(2.0);

                            match self.bulk_add_mode {
                                BulkAddMode::TableColumns => {
                                    self.show_bulk_column_picker(ui);
                                }
                                BulkAddMode::TagPattern => {
                                    ui.label("Tag Pattern:");
                                    let pattern_output =
                                        egui::TextEdit::singleline(&mut self.bulk_add_pattern)
                                            .id(pattern_id)
                                            .font(egui::TextStyle::Monospace)
                                            .hint_text("e.g. $name: $lat, $lon")
                                            .desired_width(f32::INFINITY)
                                            .show(ui);
                                    if pattern_output.response.changed() {
                                        self.bulk_add_manager.pattern_rev += 1;
                                    }
                                    if let Some(range) = pattern_output.cursor_range {
                                        self.bulk_add_caret = Some(range.primary.index.0);
                                    }
                                    pattern_output.response.response.on_hover_text(
                                        "Template built from $tags. Use $lat and $long (or $lon) for coordinates; open Tag Picker below for all fields.",
                                    );

                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Presets:");
                                        if ui
                                            .small_button("$lat, $long")
                                            .on_hover_text("Comma-separated coordinates")
                                            .clicked()
                                        {
                                            self.bulk_add_pattern = "$lat, $long".to_string();
                                            self.bulk_add_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("$lat/$long")
                                            .on_hover_text("Slash-separated coordinates")
                                            .clicked()
                                        {
                                            self.bulk_add_pattern = "$lat/$long".to_string();
                                            self.bulk_add_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("$name: $lat, $lon")
                                            .on_hover_text(
                                                "Named coordinate pairs (e.g. 'Site Alpha: 45.8, -120.3')",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add_pattern = "$name: $lat, $lon".to_string();
                                            self.bulk_add_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button(r#"latitude": $lat,.*"longitude": $long"#)
                                            .on_hover_text(
                                                "JSON objects with latitude and longitude keys",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add_pattern =
                                                r#"latitude": $lat,.*"longitude": $long"#
                                                    .to_string();
                                            self.bulk_add_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button(
                                                "$name, $lat, $lon, $antenna_height, $tx_power",
                                            )
                                            .on_hover_text(
                                                "A configured site per row. Any tag can be added the same way — use the Tag Picker below to see them all.",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add_pattern =
                                                "$name, $lat, $lon, $antenna_height, $tx_power"
                                                    .to_string();
                                            self.bulk_add_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                    });

                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .small_button("Edit as Regex")
                                            .on_hover_text(
                                                "Expand this $tag pattern into an editable raw regular expression and switch to Regex mode.",
                                            )
                                            .clicked()
                                        {
                                            match crate::app::ui::expand_tag_pattern_source(
                                                &self.bulk_add_pattern,
                                            ) {
                                                Ok((expanded, _)) => {
                                                    self.bulk_add_regex = expanded;
                                                    self.bulk_add_regex_caret = None;
                                                    self.bulk_add_regex_options =
                                                        crate::app::ui::RegexOptions {
                                                            case_insensitive: false,
                                                            dot_matches_new_line: true,
                                                        };
                                                    self.bulk_add_mode = BulkAddMode::Regex;
                                                    self.bulk_add_manager.pattern_rev += 1;
                                                }
                                                Err(err) => self.error_dialog = Some(err),
                                            }
                                        }
                                        ui.label(
                                            egui::RichText::new(
                                                "Use $tags for fields, or click Edit as Regex for full regex control.",
                                            )
                                            .weak()
                                            .small(),
                                        );
                                    });

                                    let mut pending_insert: Option<String> = None;
                                    let used_tags_scratch = self
                                        .bulk_add_manager
                                        .cached_result()
                                        .map(|r| r.used_tags.clone())
                                        .unwrap_or_default();
                                    self.show_bulk_tag_picker(
                                        ui,
                                        &used_tags_scratch,
                                        false,
                                        &mut pending_insert,
                                    );
                                    if let Some(snippet) = pending_insert {
                                        self.insert_bulk_add_snippet(
                                            &ctx,
                                            pattern_id,
                                            &snippet,
                                            true,
                                        );
                                    }
                                }
                                BulkAddMode::Regex => {
                                    ui.label("Regular Expression:");
                                    let regex_output =
                                        egui::TextEdit::singleline(&mut self.bulk_add_regex)
                                            .id(regex_id)
                                            .font(egui::TextStyle::Monospace)
                                            .hint_text(
                                                r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)",
                                            )
                                            .desired_width(f32::INFINITY)
                                            .show(ui);
                                    if regex_output.response.changed() {
                                        self.bulk_add_manager.pattern_rev += 1;
                                    }
                                    if let Some(range) = regex_output.cursor_range {
                                        self.bulk_add_regex_caret = Some(range.primary.index.0);
                                    }
                                    regex_output.response.response.on_hover_text(
                                        "Rust regular expression entered directly without outer /.../ delimiters. \
                                         Name groups like (?<lat>...) and (?<lon>...) (plus any optional tag name such as (?<name>...)), \
                                         or use positional groups 1=lat, 2=lon, 3=name.",
                                    );

                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .checkbox(
                                                &mut self.bulk_add_regex_options.case_insensitive,
                                                "Case-insensitive (?i)",
                                            )
                                            .on_hover_text("Match letters regardless of upper/lower case.")
                                            .changed()
                                        {
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .checkbox(
                                                &mut self.bulk_add_regex_options.dot_matches_new_line,
                                                "Dot matches newline (?s)",
                                            )
                                            .on_hover_text("Allow '.' to match line breaks across multiline records.")
                                            .changed()
                                        {
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        ui.label(
                                            egui::RichText::new(
                                                "^ and $ match each line; omit /.../ delimiters.",
                                            )
                                            .weak()
                                            .small(),
                                        );
                                    });

                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Presets:");
                                        if ui
                                            .small_button("Lat, Lon")
                                            .on_hover_text("Named decimal lat/lon pair")
                                            .clicked()
                                        {
                                            self.bulk_add_regex = r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add_regex_options = Default::default();
                                            self.bulk_add_regex_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Name: Lat, Lon")
                                            .on_hover_text("Named site prefix followed by lat, lon")
                                            .clicked()
                                        {
                                            self.bulk_add_regex = r"(?<name>[^:\r\n]+):\s*(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add_regex_options = Default::default();
                                            self.bulk_add_regex_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("JSON")
                                            .on_hover_text("Match latitude/longitude fields across JSON lines")
                                            .clicked()
                                        {
                                            self.bulk_add_regex = r#""latitude"\s*:\s*(?<lat>[-+]?\d+(?:\.\d+)?)[\s\S]*?"longitude"\s*:\s*(?<lon>[-+]?\d+(?:\.\d+)?)"#.to_string();
                                            self.bulk_add_regex_options = Default::default();
                                            self.bulk_add_regex_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Log LAT/LON")
                                            .on_hover_text("Extract LAT=... LON=... tokens from log lines")
                                            .clicked()
                                        {
                                            self.bulk_add_regex = r"LAT=(?<lat>[-+]?\d+(?:\.\d+)?)\s+LON=(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add_regex_options = Default::default();
                                            self.bulk_add_regex_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Positional (1, 2)")
                                            .on_hover_text("Bare positional groups: group 1 = lat, group 2 = lon")
                                            .clicked()
                                        {
                                            self.bulk_add_regex = r"([-+]?\d+(?:\.\d+)?)\s*,\s*([-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add_regex_options = Default::default();
                                            self.bulk_add_regex_caret = None;
                                            self.bulk_add_manager.pattern_rev += 1;
                                        }
                                    });

                                    let is_current = self.bulk_add_manager.result_is_current();
                                    let cached_res = self.bulk_add_manager.cached_result();
                                    if is_current
                                        && let Some(res) = &cached_res
                                        && let Some(summary) = &res.capture_summary
                                    {
                                        if summary.uses_named_coords {
                                            let labels: Vec<String> = summary
                                                .bound_tags
                                                .iter()
                                                .map(|t| format!("(?<{t}>)"))
                                                .collect();
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "Captures: {}",
                                                    labels.join(", ")
                                                ))
                                                .weak()
                                                .small(),
                                            );
                                        } else {
                                            let msg = if summary.has_positional_name {
                                                "Positional captures: group 1 → lat, group 2 → lon, group 3 → name"
                                            } else {
                                                "Positional captures: group 1 → lat, group 2 → lon"
                                            };
                                            ui.label(egui::RichText::new(msg).weak().small());
                                        }
                                        if !summary.unknown_named_groups.is_empty() {
                                            let ignored = summary
                                                .unknown_named_groups
                                                .iter()
                                                .map(|g| format!("(?<{g}>)"))
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            ui.colored_label(
                                                egui::Color32::from_rgb(255, 165, 0),
                                                format!("Ignored unrecognized named group(s): {ignored}"),
                                            )
                                            .on_hover_text(
                                                "Only known node field names and aliases (see Named Capture Groups below) are imported.",
                                            );
                                        }
                                    }

                                    let trimmed_rx = self.bulk_add_regex.trim();
                                    if is_current
                                        && let Some(res) = &cached_res
                                        && res.pattern_error.is_none()
                                        && res.valid_nodes.is_empty()
                                        && !self.bulk_add_text.trim().is_empty()
                                        && trimmed_rx.len() >= 2
                                        && trimmed_rx.starts_with('/')
                                        && trimmed_rx.ends_with('/')
                                    {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            "Tip: enter the regex directly without outer /.../ delimiters.",
                                        );
                                    }

                                    let mut pending_insert: Option<String> = None;
                                    let used_tags_scratch = cached_res
                                        .map(|r| r.used_tags.clone())
                                        .unwrap_or_default();
                                    self.show_bulk_tag_picker(
                                        ui,
                                        &used_tags_scratch,
                                        true,
                                        &mut pending_insert,
                                    );
                                    if let Some(snippet) = pending_insert {
                                        self.insert_bulk_add_regex_snippet(
                                            &ctx,
                                            regex_id,
                                            &snippet,
                                        );
                                    }
                                }
                            }
                        });
                    parsing_header.header_response.on_hover_text(
                        "Configure how pasted text is mapped or matched into nodes.",
                    );

                    let parse_status = match self.bulk_add_mode {
                        BulkAddMode::TableColumns => self.bulk_add_manager.update(
                            BulkParseSource::Table(&self.bulk_add_table),
                            &self.bulk_add_text,
                            &ctx,
                        ),
                        BulkAddMode::TagPattern => self.bulk_add_manager.update(
                            BulkParseSource::TagPattern(&self.bulk_add_pattern),
                            &self.bulk_add_text,
                            &ctx,
                        ),
                        BulkAddMode::Regex => self.bulk_add_manager.update(
                            BulkParseSource::Regex {
                                pattern: &self.bulk_add_regex,
                                options: self.bulk_add_regex_options.clone(),
                            },
                            &self.bulk_add_text,
                            &ctx,
                        ),
                    };
                    let (parse_res, is_pending) = match parse_status {
                        crate::app::bulk_parse::BulkParseStatus::Ready(res) => (res, false),
                        crate::app::bulk_parse::BulkParseStatus::Pending => {
                            (self.bulk_add_manager.cached_result().unwrap_or_default(), true)
                        }
                    };

                    if !is_pending && let Some(err) = &parse_res.pattern_error {
                        ui.add_space(2.0);
                        ui.colored_label(
                            egui::Color32::from_rgb(240, 80, 80),
                            format!("⚠ {}", err),
                        );
                    }

                    let preview_header_label = if is_pending {
                        "Preview (Parsing…)".to_string()
                    } else {
                        let mut parts =
                            vec![format!("{} valid node(s)", parse_res.valid_nodes.len())];
                        if !parse_res.invalid_ranges.is_empty() {
                            parts.push(format!(
                                "{} out of range",
                                parse_res.invalid_ranges.len()
                            ));
                        }
                        if parse_res.invalid_rows > 0 {
                            parts.push(format!("{} skipped", parse_res.invalid_rows));
                        }
                        format!("Preview ({})", parts.join(" · "))
                    };
                    let preview_header = egui::CollapsingHeader::new(preview_header_label)
                        .id_salt("bulk_add_section_preview")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if is_pending {
                                    ui.spinner();
                                    ui.label("Parsing coordinates...");
                                } else {
                                    ui.label(format!(
                                        "Matched: {} valid node(s)",
                                        parse_res.valid_nodes.len()
                                    ));
                                    if !parse_res.invalid_ranges.is_empty() {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            format!(
                                                "({} out of geographic range)",
                                                parse_res.invalid_ranges.len()
                                            ),
                                        )
                                        .on_hover_text(
                                            "Coordinates outside -90°..90° latitude or -180°..180° longitude cannot be placed on the map.",
                                        );
                                    }
                                    if parse_res.invalid_rows > 0 {
                                        let skipped_hover = if parse_res
                                            .skipped_row_reasons
                                            .is_empty()
                                        {
                                            "Rows with missing or invalid coordinates, or more columns than the mapping, are skipped.".to_string()
                                        } else {
                                            format!(
                                                "Rows with missing/invalid coordinates, unclosed quotes, or extra columns are skipped.\n\n{}",
                                                parse_res.skipped_row_reasons.join("\n")
                                            )
                                        };
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            format!("({} table rows skipped)", parse_res.invalid_rows),
                                        )
                                        .on_hover_text(skipped_hover);
                                    }
                                }
                            });

                            if !is_pending && !parse_res.skipped_row_reasons.is_empty() {
                                ui.add_space(2.0);
                                for reason in parse_res.skipped_row_reasons.iter().take(5) {
                                    ui.label(egui::RichText::new(reason).weak().small());
                                }
                                if parse_res.skipped_row_reasons.len() > 5 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "… hover skipped count above for {} more reason(s)",
                                            parse_res.skipped_row_reasons.len() - 5
                                        ))
                                        .weak()
                                        .small(),
                                    );
                                }
                            }

                            if !is_pending && !parse_res.valid_nodes.is_empty() {
                                ui.add_space(2.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("bulk_add_preview_scroll")
                                    .auto_shrink([false, true])
                                    .max_height(200.0)
                                    .show(ui, |ui| {
                                        ui.push_id("bulk_add_preview", |ui| {
                                            for (idx, node) in parse_res
                                                .valid_nodes
                                                .iter()
                                                .take(BULK_PREVIEW_ROWS)
                                                .enumerate()
                                            {
                                                let name_display =
                                                    node.name.as_deref().unwrap_or("-");
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(format!(
                                                        "{}. {} → ({:.5}, {:.5})",
                                                        idx + 1,
                                                        name_display,
                                                        node.lat,
                                                        node.lon
                                                    ));
                                                    if !node.tags.is_empty() {
                                                        let summary = node
                                                            .tags
                                                            .iter()
                                                            .map(|value| {
                                                                format!(
                                                                    "{}={}",
                                                                    value.tag, value.raw
                                                                )
                                                            })
                                                            .collect::<Vec<_>>()
                                                            .join(", ");
                                                        ui.label(
                                                            egui::RichText::new(summary)
                                                                .weak()
                                                                .small(),
                                                        )
                                                        .on_hover_text(format!(
                                                            "Settings captured for this row, applied on top of \
                                                             the node defaults when the nodes are created.\n\n{}",
                                                            describe_captured_tags(&node.tags)
                                                        ));
                                                    }
                                                    for (name, value) in node
                                                        .attributes
                                                        .iter()
                                                        .take(BULK_PREVIEW_INLINE_ATTRS)
                                                    {
                                                        ui.weak(format!(
                                                            "{} = {}",
                                                            truncate_cell(name),
                                                            truncate_cell(value)
                                                        ))
                                                        .on_hover_text(format!("{name}\n{value}"));
                                                    }
                                                    let extra_attrs = node
                                                        .attributes
                                                        .len()
                                                        .saturating_sub(BULK_PREVIEW_INLINE_ATTRS);
                                                    if extra_attrs > 0 {
                                                        let rest_hover = node
                                                            .attributes
                                                            .iter()
                                                            .skip(BULK_PREVIEW_INLINE_ATTRS)
                                                            .map(|(k, v)| format!("{k} = {v}"))
                                                            .collect::<Vec<_>>()
                                                            .join("\n");
                                                        ui.weak(format!("+{extra_attrs} more"))
                                                            .on_hover_text(rest_hover);
                                                    }
                                                });
                                            }
                                            if parse_res.valid_nodes.len() > BULK_PREVIEW_ROWS {
                                                ui.label(format!(
                                                    "... and {} more",
                                                    parse_res.valid_nodes.len() - BULK_PREVIEW_ROWS
                                                ));
                                            }
                                        });
                                    });
                            }
                        });
                    preview_header.header_response.on_hover_text(
                        "Inspect matched coordinates, captured settings, and any skipped rows before creating nodes.",
                    );

                    let groups_header_label = if self.bulk_add_group_target.is_empty() {
                        "Node Groups (optional)".to_string()
                    } else {
                        let mut count = self.bulk_add_group_target.group_ids.len();
                        if !self.bulk_add_group_target.new_group_name.trim().is_empty() {
                            count += self
                                .bulk_add_group_target
                                .new_group_name
                                .split(';')
                                .filter(|s| !s.trim().is_empty())
                                .count();
                        }
                        format!("Node Groups ({count} selected)")
                    };
                    let groups_header = egui::CollapsingHeader::new(groups_header_label)
                        .id_salt("bulk_add_section_groups")
                        .default_open(false)
                        .show(ui, |ui| {
                            crate::app::ui::windows::show_import_group_picker_ui(
                                ui,
                                "bulk_add_group_picker",
                                &self.mesh,
                                &mut self.bulk_add_group_target,
                                None,
                            );
                        });
                    groups_header.header_response.on_hover_text(
                        "Optionally assign all imported nodes to existing or new node groups.",
                    );

                    let add_label = if is_pending {
                        "Parsing...".to_string()
                    } else if parse_res.valid_nodes.is_empty() {
                        "Add Nodes".to_string()
                    } else {
                        format!("Add {} Nodes", parse_res.valid_nodes.len())
                    };
                    let clipboard_pending = self.bulk_add_manager.clipboard_pending();
                    let add_enabled =
                        !is_pending && !clipboard_pending && !parse_res.valid_nodes.is_empty();
                    let disabled_reason = if is_pending {
                        "Wait for parsing to finish."
                    } else if clipboard_pending {
                        "Wait for clipboard paste to finish."
                    } else if parse_res.pattern_error.is_some() {
                        match self.bulk_add_mode {
                            BulkAddMode::TableColumns => {
                                "Fix the column mapping error above first."
                            }
                            BulkAddMode::TagPattern => "Fix the tag pattern error above first.",
                            BulkAddMode::Regex => {
                                "Fix the regular expression error above first."
                            }
                        }
                    } else {
                        "Paste text containing at least one valid coordinate pair first."
                    };
                    *footer_state.borrow_mut() = Some((add_label, add_enabled, disabled_reason));
                    ready_nodes = Some(parse_res);
                },
                |ui| {
                    if let Some((add_label, add_enabled, disabled_reason)) =
                        footer_state.borrow().as_ref()
                    {
                        ui.add_space(4.0);
                        let add_btn = ui
                            .add_enabled(*add_enabled, egui::Button::new(add_label))
                            .on_hover_text("Create and select nodes from all matched coordinates, then fit their positions with geographic context")
                            .on_disabled_hover_text(*disabled_reason);
                        if add_btn.clicked() {
                            add_clicked = true;
                        }
                    }
                },
            );
        });
                if add_clicked && let Some(parse_res) = ready_nodes {
                    self.prepare_bulk_add(parse_res, &ctx);
                } else if !is_open {
                    self.show_bulk_add_nodes_dialog = false;
                    self.bulk_add_manager.cancel_active();
                }
            },
        );
    }

    /// Selects newly created nodes and frames their positions at a useful ground scale.
    fn focus_added_nodes(&mut self, nodes: &[crate::graph::models::NodeProfile]) {
        if let Some(view) = crate::app::added_node_view::calculate_added_node_view(
            nodes,
            &self.mesh,
            self.added_node_viewport(),
        ) {
            self.apply_added_node_view(nodes.iter().map(|node| node.id).collect(), view);
        }
    }

    fn added_node_viewport(&self) -> egui::Vec2 {
        self.map_viewport_size.unwrap_or_else(|| {
            egui::vec2(
                if self.last_window_width > 10.0 {
                    self.last_window_width
                } else {
                    800.0
                },
                if self.last_window_height > 10.0 {
                    self.last_window_height
                } else {
                    600.0
                },
            )
        })
    }

    fn apply_added_node_view(
        &mut self,
        ids: std::collections::HashSet<crate::graph::models::NodeId>,
        view: crate::app::added_node_view::AddedNodeView,
    ) {
        self.selected_nodes = ids;
        self.amateur.selected.clear();
        self.selected_link = None;
        self.selected_link_eval = None;
        self.selected_link_details = None;
        self.neighbor_filter = None;
        self.map_manager.memory.center_at(view.center);
        let _ = self.map_manager.memory.set_zoom(view.zoom);
    }

    fn prepare_bulk_add(&mut self, parsed: Arc<super::BulkParseResult>, ctx: &egui::Context) {
        self.commit_groups_edit();
        let mut mesh = self.mesh.clone();
        let defaults = BulkNodeDefaults {
            group_target: self.bulk_add_group_target.clone(),
            hex_resolution_m: self.coverage_hex_resolution_m,
            angular_resolution_deg: self.coverage_angular_resolution_deg,
        };
        let viewport = self.added_node_viewport();
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let repaint = ctx.clone();
        self.bulk_add_submit = Some(BulkSubmit {
            epoch: self.network_document.epoch,
            authored_revision: self.network_document.authored_revision(),
            topology_revision: self.mesh.topology_revision(),
            cancel,
            receiver,
        });
        std::thread::spawn(move || {
            let result =
                Self::prepare_bulk_nodes(&mut mesh, &parsed.valid_nodes, &defaults, &worker_cancel)
                    .map(
                        |BuiltBulkNodes {
                             nodes,
                             problems,
                             groups,
                         }| {
                            let view = crate::app::added_node_view::calculate_added_node_view(
                                &nodes, &mesh, viewport,
                            );
                            let ids = nodes.iter().map(|node| node.id).collect();
                            let command = NetworkCommand::MultipleNodesAdded(nodes);
                            let command = match groups {
                                Some(groups) => NetworkCommand::Compound(vec![groups, command]),
                                None => command,
                            };
                            PreparedBulkAdd {
                                mesh,
                                command,
                                ids,
                                view,
                                report: (!problems.is_empty())
                                    .then(|| bulk_import_report(&problems)),
                            }
                        },
                    );
            let _ = sender.send(result);
            repaint.request_repaint();
        });
    }

    fn show_bulk_add_progress(&mut self, ctx: &egui::Context) {
        let Some(job) = self.bulk_add_submit.as_ref() else {
            return;
        };
        let mut open = true;
        let mut cancel = false;
        egui::Window::new("Preparing imported nodes")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Preparing nodes, radio settings, and groups…");
                });
                cancel = ui
                    .button("Cancel")
                    .on_hover_text("Stop preparing the import and keep the input for retry.")
                    .clicked();
            });
        if !open || cancel {
            self.bulk_add_submit = None;
            return;
        }
        let reply = match job.receiver.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("The node import worker stopped.".into()),
        };
        let current = job.epoch == self.network_document.epoch
            && job.authored_revision == self.network_document.authored_revision()
            && job.topology_revision == self.mesh.topology_revision();
        self.bulk_add_submit = None;
        match reply {
            Ok(prepared) if current => {
                let old = std::mem::replace(&mut self.mesh, prepared.mesh);
                if old.link_count() > 4096 || old.node_count() > 4096 {
                    std::thread::spawn(move || drop(old));
                }
                if let Some(view) = prepared.view {
                    self.apply_added_node_view(prepared.ids, view);
                }
                self.new_group_color_draft = self.mesh.next_default_group_color();
                self.push_command(prepared.command);
                self.save_network();
                if let Some(report) = prepared.report {
                    self.error_dialog = Some(report);
                }
                self.show_bulk_add_nodes_dialog = false;
                self.bulk_add_group_target.clear();
                self.clear_bulk_add_input(ctx);
            }
            Ok(obsolete) => {
                std::thread::spawn(move || drop(obsolete));
                self.error_dialog = Some("The network or its calculated links changed during preparation. Add Nodes again to use the current network.".into());
            }
            Err(error) => self.error_dialog = Some(error),
        }
    }

    /// Creates a node per matched record with its settings and custom attributes.
    /// Returns the new nodes alongside one message per setting that
    /// could not be applied and any newly created group-catalog command.
    fn prepare_bulk_nodes(
        mesh: &mut crate::graph::routing::MeshNetwork,
        parsed_nodes: &[super::ParsedBulkNode],
        defaults: &BulkNodeDefaults,
        cancel: &AtomicBool,
    ) -> Result<BuiltBulkNodes, String> {
        let ids = mesh.reserve_node_ids(parsed_nodes.len())?;
        let systems: Vec<(String, String)> = mesh
            .systems
            .values()
            .map(|system| (system.id.clone(), system.name.clone()))
            .collect();

        let before_groups = mesh.groups.clone();
        let batch_group_ids = mesh.resolve_import_group_target(&defaults.group_target);

        // Ids and names are settled up front so `$azimuth_target` can name a
        // node from this same batch, not just one already in the network.
        let base_count = mesh.node_count();
        let mut names = Vec::with_capacity(parsed_nodes.len());
        for (i, parsed) in parsed_nodes.iter().enumerate() {
            names.push(
                parsed
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("Node {}", base_count + i + 1)),
            );
        }
        let mut aimable: Vec<(String, crate::graph::models::NodeId)> = mesh
            .nodes()
            .map(|node| (node.name.clone(), node.id))
            .collect();
        aimable.extend(names.iter().cloned().zip(ids.iter().copied()));

        let tag_ctx = TagContext::new(&systems, &aimable);
        let mut new_nodes = Vec::with_capacity(parsed_nodes.len());
        let mut problems = Vec::new();
        for ((parsed, &id), name) in parsed_nodes.iter().zip(&ids).zip(&names) {
            if cancel.load(Ordering::Relaxed) {
                return Err("Node import canceled.".into());
            }
            let mut node = crate::graph::models::NodeProfile {
                id,
                name: name.clone(),
                shortname: None,
                attributes: parsed.attributes.clone(),
                lat: parsed.lat,
                lon: parsed.lon,
                coverage_range_m: None,
                coverage_resolution_m: defaults.hex_resolution_m,
                coverage_angular_resolution_deg: defaults.angular_resolution_deg,
                ..Default::default()
            };
            for problem in bulk_tags::apply_tags(&mut node, &parsed.tags, &tag_ctx) {
                problems.push(format!("{}: {}", name, problem));
            }
            let raw_group_tokens = std::mem::take(&mut node.groups);
            for token in raw_group_tokens {
                if let Some(group_id) = mesh.ensure_group_by_display_name(&token, None) {
                    node.add_group(group_id);
                }
            }
            for group_id in &batch_group_ids {
                node.add_group(group_id.clone());
            }
            node.normalize_groups();
            mesh.add_node(node.clone());
            new_nodes.push(node);
        }
        let groups_cmd = (mesh.groups != before_groups).then(|| NetworkCommand::GroupsChanged {
            before: before_groups,
            after: mesh.groups.clone(),
        });
        Ok(BuiltBulkNodes {
            nodes: new_nodes,
            problems,
            groups: groups_cmd,
        })
    }

    fn insert_text_at_caret(
        target: &mut String,
        caret: &mut Option<usize>,
        ctx: &egui::Context,
        id: egui::Id,
        snippet: &str,
        auto_comma: bool,
    ) {
        let char_len = target.chars().count();
        let at = caret.unwrap_or(char_len).min(char_len);
        let needs_separator = auto_comma
            && at == char_len
            && target
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | '|' | '/' | ':'));
        let insertion = if needs_separator {
            format!(", {}", snippet)
        } else {
            snippet.to_string()
        };

        let byte_at = target
            .char_indices()
            .nth(at)
            .map(|(byte, _)| byte)
            .unwrap_or(target.len());
        target.insert_str(byte_at, &insertion);

        let new_caret = at + insertion.chars().count();
        *caret = Some(new_caret);
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(new_caret),
            )));
        state.store(ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));
    }

    /// Inserts `snippet` into the bulk-add tag pattern at the caret.
    fn insert_bulk_add_snippet(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        snippet: &str,
        auto_comma: bool,
    ) {
        Self::insert_text_at_caret(
            &mut self.bulk_add_pattern,
            &mut self.bulk_add_caret,
            ctx,
            id,
            snippet,
            auto_comma,
        );
        self.bulk_add_manager.pattern_rev += 1;
    }

    /// Inserts `snippet` into the raw regular expression at the caret verbatim.
    fn insert_bulk_add_regex_snippet(&mut self, ctx: &egui::Context, id: egui::Id, snippet: &str) {
        Self::insert_text_at_caret(
            &mut self.bulk_add_regex,
            &mut self.bulk_add_regex_caret,
            ctx,
            id,
            snippet,
            false,
        );
        self.bulk_add_manager.pattern_rev += 1;
    }

    /// The tag palette: every placeholder or named capture group the importer understands,
    /// grouped the way the node editor is, filterable, and one click from the pattern/regex.
    fn show_bulk_tag_picker(
        &mut self,
        ui: &mut egui::Ui,
        used_tags: &[&'static str],
        is_regex: bool,
        pending_insert: &mut Option<String>,
    ) {
        let (title, id_salt, header_hover, hint_text) = if is_regex {
            (
                "Named Capture Groups",
                "bulk_add_regex_tags_section",
                "Insert (?<tag>...) named capture groups for node fields at the cursor.",
                "Click a field to insert a (?<tag>...) capture group at the cursor.",
            )
        } else {
            (
                "Tag Picker",
                "bulk_add_tag_picker_section",
                "Browse all $tag placeholders and click one to insert it at the cursor.",
                "Click a tag to insert it at the cursor.",
            )
        };
        let header = egui::CollapsingHeader::new(title)
            .id_salt(id_salt)
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Filter:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bulk_add_tag_filter)
                            .desired_width(180.0)
                            .hint_text("height, power, system..."),
                    )
                    .on_hover_text("Show only tags whose name, field, or unit contains this text.");
                    if ui
                        .small_button("Clear")
                        .on_hover_text("Show every tag again")
                        .clicked()
                    {
                        self.bulk_add_tag_filter.clear();
                    }
                    ui.label(egui::RichText::new(hint_text).weak().small());
                });

                let filter = self.bulk_add_tag_filter.trim().to_ascii_lowercase();
                let accent = ui.visuals().selection.bg_fill;
                let mut shown = 0usize;
                ui.push_id(("bulk_tag_picker", is_regex), |ui| {
                    for group in TagGroup::ALL {
                        if is_regex && group == TagGroup::Structure {
                            continue;
                        }
                        let tags: Vec<&'static bulk_tags::BulkTag> = ALL_TAGS
                            .iter()
                            .filter(|tag| {
                                tag.group == group
                                    && (super::interface_level::shows(
                                        crate::app::InterfaceLevel::Advanced,
                                    ) || tag.name != "height_ref")
                                    && tag_matches_filter(tag, &filter)
                            })
                            .collect();
                        if tags.is_empty() {
                            continue;
                        }
                        shown += tags.len();
                        ui.label(egui::RichText::new(group.label()).strong())
                            .on_hover_text(group.description());
                        ui.horizontal_wrapped(|ui| {
                            for tag in tags {
                                let in_pattern = used_tags.contains(&tag.name);
                                let button_label = if is_regex {
                                    format!("(?<{}>)", tag.name)
                                } else {
                                    tag.placeholder()
                                };
                                let mut text = egui::RichText::new(button_label).monospace();
                                if in_pattern {
                                    text = text.color(accent);
                                }
                                let snippet = if is_regex {
                                    tag.named_capture_snippet()
                                } else {
                                    tag.placeholder()
                                };
                                let mut hover = tag.tooltip();
                                if is_regex {
                                    hover.push_str(&format!("\n\nInserts: {snippet}"));
                                }
                                if in_pattern {
                                    hover.push_str(if is_regex {
                                        "\n\nAlready captured in the regex."
                                    } else {
                                        "\n\nAlready used in the pattern."
                                    });
                                }
                                if ui
                                    .add(egui::Button::new(text).small())
                                    .on_hover_text(hover)
                                    .clicked()
                                {
                                    *pending_insert = Some(snippet);
                                }
                            }
                        });
                        ui.add_space(2.0);
                    }
                });
                if shown == 0 {
                    ui.label(egui::RichText::new("No tag matches that filter.").weak());
                }
            });
        header.header_response.on_hover_text(header_hover);
    }

    /// Maps pasted columns to built-in settings or named attributes.
    fn show_bulk_column_picker(&mut self, ui: &mut egui::Ui) {
        if self.bulk_add_text.trim().is_empty() {
            ui.weak("Paste a spreadsheet or delimited table to start mapping columns.");
            return;
        }

        let table = &mut self.bulk_add_table;
        let manager = &mut self.bulk_add_manager;
        if let Some(delimiter) = manager
            .column_cache
            .suggest_delimiter(&self.bulk_add_text, manager.text_rev)
        {
            table.delimiter = delimiter;
        }

        ui.horizontal(|ui| {
            ui.label("Separator");
            egui::ComboBox::from_id_salt("bulk_add_delimiter")
                .selected_text(table.delimiter.label())
                .show_ui(ui, |ui| {
                    for delimiter in Delimiter::ALL {
                        ui.selectable_value(&mut table.delimiter, delimiter, delimiter.label())
                            .on_hover_text(format!(
                                "Read columns separated by {}.",
                                delimiter.label().to_ascii_lowercase()
                            ));
                    }
                })
                .response
                .on_hover_text(
                    "The separator between columns. RidgeCast suggests one from the leading rows.",
                );
        });

        let delimiter = table.delimiter;
        let (rows, detected_header, sample_max_cols) =
            manager
                .column_cache
                .get_sample_rows(&self.bulk_add_text, manager.text_rev, delimiter);
        let Some(first) = rows.first() else {
            return;
        };
        let col_count = if table.has_header {
            first.len()
        } else {
            sample_max_cols.max(first.len())
        };
        let source_changed = self.bulk_add_columns_source.as_ref().is_none_or(
            |(prior_first, prior_col_count, prior_delimiter, prior_detected_header)| {
                *prior_delimiter != delimiter
                    || *prior_col_count != col_count
                    || (*prior_detected_header != detected_header && detected_header)
                    || (table.has_header && prior_first != first)
            },
        );
        if source_changed {
            table.has_header = detected_header;
        }
        let header_changed = ui
            .checkbox(&mut table.has_header, "First row contains headers")
            .on_hover_text("Use the first row as column headings and skip it when adding nodes.")
            .changed();
        let effective_col_count = if table.has_header {
            first.len()
        } else {
            sample_max_cols.max(first.len())
        };
        let mut mapping_changed = source_changed || header_changed;
        if source_changed {
            let mut used_tags = std::collections::HashSet::new();
            table.columns = (0..effective_col_count)
                .map(|i| {
                    let heading = first.get(i).map(String::as_str).unwrap_or("");
                    if table.has_header
                        && let Some(tag) = bulk_tags::guess_tag_for_header(heading)
                        && used_tags.insert(tag)
                    {
                        ColumnMapping::Tag(tag)
                    } else {
                        ColumnMapping::Skip
                    }
                })
                .collect();
        } else if header_changed {
            if table.has_header {
                table.columns.resize(first.len(), ColumnMapping::Skip);
                let mut used_tags: std::collections::HashSet<&'static str> = table
                    .columns
                    .iter()
                    .filter_map(|column| match column {
                        ColumnMapping::Tag(tag) => Some(*tag),
                        _ => None,
                    })
                    .collect();
                for (column, heading) in table.columns.iter_mut().zip(first) {
                    if *column == ColumnMapping::Skip
                        && let Some(tag) = bulk_tags::guess_tag_for_header(heading)
                        && used_tags.insert(tag)
                    {
                        *column = ColumnMapping::Tag(tag);
                    }
                }
            } else {
                table
                    .columns
                    .resize(effective_col_count, ColumnMapping::Skip);
            }
        }
        if source_changed || header_changed {
            self.bulk_add_columns_source = Some((
                first.clone(),
                effective_col_count,
                delimiter,
                detected_header,
            ));
        }

        if table.has_header
            && ui
                .add_enabled(
                    table.columns.iter().zip(first).any(|(column, heading)| {
                        *column == ColumnMapping::Skip && !heading.trim().is_empty()
                    }),
                    egui::Button::new("Keep Unmapped Headers as Attributes"),
                )
                .on_hover_text(
                    "Import each skipped column with a header as a custom attribute named after that header.",
                )
                .on_disabled_hover_text("All columns with headers are already mapped.")
                .clicked()
        {
            let mut used_attributes: std::collections::HashSet<String> = table
                .columns
                .iter()
                .filter_map(|column| match column {
                    ColumnMapping::Attribute(name) => {
                        let trimmed = name.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    }
                    _ => None,
                })
                .collect();
            for (column, heading) in table.columns.iter_mut().zip(first) {
                let base = heading.trim();
                if *column == ColumnMapping::Skip && !base.is_empty() {
                    let mut candidate = base.to_owned();
                    let mut suffix: usize = 2;
                    while !used_attributes.insert(candidate.clone()) {
                        candidate = format!("{base} ({suffix})");
                        suffix += 1;
                    }
                    *column = ColumnMapping::Attribute(candidate);
                }
            }
            mapping_changed = true;
        }

        let value_row = rows.get(usize::from(table.has_header));
        egui::ScrollArea::vertical()
            .id_salt("bulk_add_columns_scroll")
            .auto_shrink([false, true])
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("bulk_add_columns")
                    .num_columns(3)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Column");
                        ui.strong("Sample value");
                        ui.strong("Import as");
                        ui.end_row();
                        let mut claimed_tag = None;
                        for (index, column) in table.columns.iter_mut().enumerate() {
                            let heading = first.get(index).map(String::as_str).unwrap_or_default();
                            let heading = if table.has_header { heading } else { "" };
                            let label = if heading.is_empty() {
                                format!("Column {}", index + 1)
                            } else {
                                truncate_cell(heading)
                            };
                            ui.label(label).on_hover_text(if heading.is_empty() {
                                format!("Column {} (no header)", index + 1)
                            } else {
                                heading.to_owned()
                            });
                            let sample = value_row
                                .and_then(|row| row.get(index))
                                .map(String::as_str)
                                .unwrap_or_default();
                            ui.weak(truncate_cell(sample)).on_hover_text(if sample.is_empty() {
                                "Empty cell in sample row"
                            } else {
                                sample
                            });
                            ui.vertical(|ui| {
                                let prior = column.clone();
                                egui::ComboBox::from_id_salt(("bulk_add_column", index))
                                    .selected_text(match &*column {
                                        ColumnMapping::Skip => "Skip",
                                        ColumnMapping::Tag(tag) => {
                                            bulk_tags::tag_by_name(tag).map_or(*tag, |tag| tag.label)
                                        }
                                        ColumnMapping::Attribute(_) => "Custom attribute",
                                    })
                                    .width(155.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(column, ColumnMapping::Skip, "Skip")
                                            .on_hover_text("Skip this column during import.");
                                        if ui
                                            .selectable_label(
                                                matches!(column, ColumnMapping::Attribute(_)),
                                                "Custom attribute",
                                            )
                                            .on_hover_text(
                                                "Keep the cell value as text on each node.",
                                            )
                                            .clicked()
                                            && !matches!(column, ColumnMapping::Attribute(_))
                                        {
                                            *column = ColumnMapping::Attribute(heading.to_owned());
                                        }
                                        for group in TagGroup::ALL {
                                            if group == TagGroup::Structure {
                                                continue;
                                            }
                                            ui.weak(group.label());
                                            for tag in ALL_TAGS.iter().filter(|tag| {
                                                tag.group == group
                                                    && (super::interface_level::shows(
                                                        crate::app::InterfaceLevel::Advanced,
                                                    ) || tag.name != "height_ref")
                                            }) {
                                                ui.selectable_value(
                                                    column,
                                                    ColumnMapping::Tag(tag.name),
                                                    tag.label,
                                                )
                                                .on_hover_text(tag.tooltip());
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text(
                                        "Choose which node setting or attribute this column fills in.",
                                    );
                                if let ColumnMapping::Attribute(name) = column {
                                    ui.add(
                                        egui::TextEdit::singleline(name)
                                            .hint_text("Attribute name")
                                            .desired_width(155.0),
                                    )
                                    .on_hover_text(
                                        "Name shown in the Node Editor. Each custom attribute needs a unique name.",
                                    );
                                }
                                if *column != prior {
                                    mapping_changed = true;
                                    if let ColumnMapping::Tag(tag) = *column {
                                        claimed_tag = Some((index, tag));
                                    }
                                }
                            });
                            ui.end_row();
                        }
                        if let Some((claimed_by, tag)) = claimed_tag {
                            for (index, column) in table.columns.iter_mut().enumerate() {
                                if index != claimed_by && *column == ColumnMapping::Tag(tag) {
                                    *column = ColumnMapping::Skip;
                                }
                            }
                        }
                    });
            });
        if mapping_changed {
            manager.pattern_rev += 1;
        }

        // Preserve the shortcut for creating an editable tag pattern from standard columns.
        if !table
            .columns
            .iter()
            .any(|column| matches!(column, ColumnMapping::Attribute(_)))
        {
            let tags: Vec<_> = table
                .columns
                .iter()
                .map(|column| match column {
                    ColumnMapping::Tag(tag) => Some(*tag),
                    _ => None,
                })
                .collect();
            if tags.iter().any(Option::is_some)
                && ui
                    .button("Apply to Tag Pattern")
                    .on_hover_text(
                        "Build a $tag pattern from these column settings and switch to Tag Pattern mode. Check the preview again after switching.",
                    )
                    .clicked()
            {
                self.bulk_add_pattern = bulk_tags::build_pattern(&tags, delimiter);
                self.bulk_add_caret = None;
                self.bulk_add_mode = BulkAddMode::TagPattern;
                manager.pattern_rev += 1;
            }
        }
    }

    /// The bottom status bar: save state, link and coverage progress with ETAs, LiDAR storage
    /// warning, and a right-aligned downloads summary. Only reads shared progress state, so it is
    /// cheap; it requests a timed repaint while downloads are active so counts keep updating.
    pub(crate) fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::StatusBar),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let ham_links_active = advanced && self.amateur.is_calculating_candidate_links();
                let link_label = ui.label("Links");
                if self.is_calculating {
                    let hover = format!("{}\n\n{}", self.calc_status, step_hover(&self.link_phases));
                    let bar = status_progress(
                        ui,
                        self.calc_progress,
                        super::calculation_dialog::overall_text(
                            self.calc_progress,
                            self.calc_start_time,
                        ),
                    );
                    if progress_link(link_label, hover.clone()) | progress_link(bar, hover) {
                        self.show_calculation_dialog = true;
                    }
                } else {
                    let count = self.mesh.links().count();
                    let status = if self.links_superseded {
                        format!("Incomplete ({count})")
                    } else {
                        format!("Calculated ({count})")
                    };
                    status_readout(ui, &status).on_hover_text(status);
                }

                let coverage = self.current_full_coverage();
                if self.is_calculating_coverage || ham_links_active || coverage.is_some()
                    || self.coverage_display_preview || self.coverage_canceled || self.pending_coverage_request.is_some() {
                    ui.separator();
                    let label = ui.label("Coverage");
                    if self.is_calculating_coverage {
                        let (progress, text) = self.coverage_progress_meter();
                        let mut hover = step_hover(&self.coverage_phases);
                        let work = self.node_work.coverage_summary(self.active_coverage_version);
                        if let Some(activity) = work.activity_text(self.coverage_engine_name()) {
                            hover = format!("{activity}\n\n{hover}");
                        }
                        let bar = status_progress(ui, progress, text);
                        if progress_link(label, hover.clone()) | progress_link(bar, hover) {
                            self.show_calculation_dialog = true;
                        }
                    } else {
                        let status = if let Some(coverage) = coverage {
                            if coverage.outcome.unavailable_paths > 0 { "Terrain gaps" }
                            else if coverage.outcome.visible_cells == 0 { "No coverage" }
                            else { "Complete" }
                        } else if self.pending_coverage_request.is_some() {
                            "Awaiting approval"
                        } else if self.coverage_canceled {
                            "Canceled"
                        } else if self.coverage_display_preview {
                            "Drag preview"
                        } else {
                            "Idle"
                        };
                        status_readout(ui, status);
                    }
                }

                if ham_links_active {
                    ui.separator();
                    let label = ui.label("Ham links");
                    let progress = self.amateur.operation_progress;
                    let bar = status_progress(
                        ui,
                        progress,
                        super::calculation_dialog::overall_text(
                            progress,
                            self.amateur.analysis_started_at,
                        ),
                    );
                    let hover = format!(
                        "{}\n\nClick to open Calculation Progress.",
                        self.amateur.operation_message
                    );
                    if progress_link(label, hover.clone()) | progress_link(bar, hover) {
                        self.show_calculation_dialog = true;
                    }
                }

                if !self.is_online_network() {
                    ui.separator();
                    self.show_document_save_status(ui);
                }

                if advanced && self.amateur.is_loading_viewport() {
                    ui.separator();
                    ui.label("Amateur licenses");
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .animate(true)
                            .text("Loading…")
                            .desired_width(130.0),
                    )
                    .on_hover_text("Loading amateur licenses for the visible map");
                } else if advanced && self.amateur.is_viewport_too_broad() {
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Amateur licenses: zoom in to display")
                            .color(ui.visuals().weak_text_color()),
                    );
                }

                if self.height_study.show_impact
                    && ui.button("Height impact map")
                        .on_hover_text("Green cells gained coverage and red cells lost it in the last height comparison. Click to reopen the study or hide the impact layer.")
                        .clicked()
                {
                    self.open_height_study();
                }
                if !self.height_study.show_impact
                    && self.packet_delivery.active_overlay(self.packet_delivery_context()).is_some()
                    && ui.button("Show RF coverage")
                        .on_hover_text("The map is showing Packet Delivery probabilities. Click to restore the normal RF coverage layer.")
                        .clicked()
                {
                    self.packet_delivery.hide_probability_overlay();
                    ui.ctx().request_repaint();
                }

                // The shared notice is "<headline>\n<warning>"; only the warning part is surfaced,
                // and only for the run that is actually active.
                let lidar_warning = [
                    (self.is_calculating, &self.link_lidar_storage),
                    (self.is_calculating_coverage, &self.coverage_lidar_storage),
                ]
                .into_iter()
                .filter(|(active, _)| *active)
                .find_map(|(_, storage)| {
                    storage
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .and_then(|notice| {
                            notice
                                .split_once('\n')
                                .map(|(_, warning)| warning.to_string())
                        })
                });
                if advanced
                    && let Some(warning) = lidar_warning
                    && ui
                        .button(egui::RichText::new("⚠ LiDAR storage").color(egui::Color32::YELLOW))
                        .on_hover_text(warning)
                        .clicked()
                {
                    self.show_calculation_dialog = true;
                }

                // Right-aligned background downloads/decodes indicator
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    use crate::engine::download_tracker::DownloadStatus;
                    let downloads = crate::engine::download_tracker::get_active_downloads();
                    let running = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Running)
                        .count();
                    let running_batches = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Running)
                        .filter_map(|d| d.work);
                    let batch_count = running_batches.clone().count();
                    let pending: usize = running_batches.map(|work| work.pending()).sum();
                    let failed = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Failed)
                        .count();
                    let paused = downloads
                        .iter()
                        .filter(|d| d.status == DownloadStatus::Paused)
                        .count();
                    let control_state = self.terrain_manager.download_control_state();
                    let breakers = self.terrain_manager.circuit_breaker_status();

                    // Prefetch progress is only worth showing here while the Downloads window
                    // has something to show for it; otherwise the click opens an empty list.
                    let prefetch_active = self.terrain_manager.prefetch_progress().is_some();
                    let prefetch = self
                        .terrain_manager
                        .prefetch_progress()
                        .filter(|_| !downloads.is_empty());
                    if running > 0 || prefetch.is_some() {
                        ui.spinner();
                    }

                    let mut parts = Vec::new();
                    if let Some((done, total)) = prefetch {
                        parts.push(format!("prefetching terrain {}/{}", done, total));
                    }
                    if batch_count > 0 {
                        parts.push(format!("LiDAR {pending} pending"));
                    }
                    let other_downloads = running - batch_count;
                    if other_downloads > 0 {
                        parts.push(format!(
                            "{} download{} active",
                            other_downloads,
                            if other_downloads == 1 { "" } else { "s" }
                        ));
                    }
                    if failed > 0 {
                        parts.push(format!("{} failed", failed));
                    }
                    match control_state {
                        crate::engine::download_tracker::DownloadControlState::Offline => {
                            parts.push("offline".to_string());
                        }
                        crate::engine::download_tracker::DownloadControlState::Paused => {
                            parts.push(format!("{} paused", paused));
                        }
                        crate::engine::download_tracker::DownloadControlState::Running => {}
                    }
                    for (src, secs) in &breakers {
                        parts.push(format!("{} paused {}s", src, secs));
                    }
                    let (label_text, color) = if parts.is_empty() {
                        (
                            "Downloads: idle".to_string(),
                            ui.visuals().weak_text_color(),
                        )
                    } else if failed > 0
                        || !breakers.is_empty()
                        || control_state
                            != crate::engine::download_tracker::DownloadControlState::Running
                    {
                        (parts.join("  |  "), egui::Color32::from_rgb(220, 90, 60))
                    } else {
                        (parts.join("  |  "), ui.visuals().text_color())
                    };

                    let response = ui
                        .add(egui::Label::new(
                            egui::RichText::new(label_text).color(color),
                        ))
                        .interact(egui::Sense::click())
                        .on_hover_text("Click to open the downloads window");
                    if response.clicked() {
                        self.show_downloads_dialog = !self.show_downloads_dialog;
                    }

                    if running > 0
                        || prefetch_active
                        || !breakers.is_empty()
                        || control_state
                            != crate::engine::download_tracker::DownloadControlState::Running
                    {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(500));
                    }
                });
            });
            if self.is_online_network() {
                ui.separator();
                ui.horizontal_wrapped(|ui| self.show_document_save_status(ui));
            }
        });
            },
        );
    }

    /// Opens the Node Editor companion guide from the Edit or Help menu.
    ///
    /// With no node editor open it first opens one on the first selected node (or the first
    /// node), so the guide has something to sit beside. When there is no node at all it opens
    /// the guide's documentation page instead.
    fn open_node_editor_guide(&mut self) {
        let target_node = self
            .selected_nodes
            .iter()
            .copied()
            .next()
            .or_else(|| self.mesh.nodes().next().map(|n| n.id));
        if self.editing_node.is_none()
            && self.bulk_editing_nodes.is_none()
            && let Some(first) = target_node
        {
            self.open_node_editor(&[first]);
        }
        let node_editor_open = self.editing_node.is_some() || self.bulk_editing_nodes.is_some();
        self.node_guide
            .sync(node_editor_open, self.node_guide_auto_show);
        if node_editor_open {
            self.node_guide.reopen(None);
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
                let mut help = FileMenuHelp::default();
                let file_menu = ui.menu_button("File", |ui| {
                    use crate::app::menu_commands::MenuCommand as Command;
                    use crate::app::file_commands::FileCommand as File;
                    self.menu_command_button(ui, Command::New, "New Network", "Create an empty local network after handling unsaved work.", Some(&mut help));
                    self.menu_command_button(ui, Command::Open, "Open Network…", "Open a local network, a private admin file, or an online working file after handling unsaved work.", Some(&mut help));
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
                        self.menu_file_button(ui, File::MergeNetwork, "Merge Network…", "Add nodes and their radio systems from another network. If a node name already exists here, keep the existing node.", Some(&mut help));
                        if advanced {
                            let importing = self.importing_nodes.load(std::sync::atomic::Ordering::Relaxed);
                            let blocked = self.is_online_network().then_some(IMPORT_REQUIRES_LOCAL)
                                .or(importing.then_some("Wait for the source import to finish, or cancel it in the import window."));
                            if help.button(ui, "Nodes from Online Sources…", "Configure sources and import nodes from a fresh download or cached data.", blocked) {
                                self.show_node_sources_window = true;
                                ui.close();
                            }
                        }
                        ui.separator();
                        self.menu_file_button(ui, File::RadioMobileUnits, "Radio Mobile Units (CSV)…", "Import Radio Mobile unit locations and radio parameters into this network.", Some(&mut help));
                        self.menu_file_button(ui, File::RadioMobileCoverage, "Legacy Site List…", "Import node locations from comma-separated name, latitude, longitude rows.", Some(&mut help));
                        ui.separator();
                        self.file_import_group_target
                            .group_ids
                            .retain(|gid| self.mesh.groups.contains_key(gid));
                        let mut target_names: Vec<String> = self
                            .file_import_group_target
                            .group_ids
                            .iter()
                            .filter_map(|gid| self.mesh.get_group(gid).map(|g| g.name.clone()))
                            .collect();
                        for part in self.file_import_group_target.new_group_name.split(';') {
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
                        let groups = ui.add_enabled_ui(!self.is_online_network(), |ui| ui.menu_button(group_summary, |ui| {
                            let groups = self.mesh.available_groups();
                            if groups.is_empty() {
                                ui.weak("No existing groups defined yet.");
                            } else {
                                for group in &groups {
                                    let mut checked = self
                                        .file_import_group_target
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
                                                    .file_import_group_target
                                                    .group_ids
                                                    .contains(&group.id)
                                                {
                                                    self.file_import_group_target
                                                        .group_ids
                                                        .push(group.id.clone());
                                                }
                                            } else {
                                                self.file_import_group_target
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
                                    &mut self.file_import_group_target.new_group_name,
                                )
                                .desired_width(180.0)
                                .hint_text("New group (; for multiple)"),
                            )
                            .on_hover_text("Optional new group name(s) to create and assign to imported nodes from Merge Network, Radio Mobile CSV, or Legacy Site List.");
                            if !self.file_import_group_target.is_empty()
                                && ui
                                    .button("Clear Target Groups")
                                    .on_hover_text("Do not pre-assign imported nodes to any group.")
                                    .clicked()
                            {
                                self.file_import_group_target.clear();
                            }
                            help.include(ui);
                        }));
                        help.item(groups.inner.response,
                            "Choose groups for new nodes from Merge Network, Radio Mobile Units CSV, and Legacy Site List imports.",
                            self.is_online_network().then_some("Target groups apply to local file imports. Open a local network, or use Export Local Copy and open the exported file."));
                        if advanced {
                            ui.separator();
                            if help.button(ui, "Vector Overlays (KML, GeoJSON, GPX)…", "Import KML, KMZ, GeoJSON, or GPX reference layers.",
                                self.vector_import.busy().then_some("Finish the current vector import or close its file picker, then try again.")) {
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
                    if ui.add_enabled(self.can_edit_shared_nodes(), egui::Button::new("Add Node at Coordinates…")).on_hover_text("Create one node from latitude and longitude.").on_disabled_hover_text(super::windows::VIEW_ONLY_NETWORK).clicked() { self.show_add_node_dialog = true; ui.close(); }
                    if self.is_online_network() {
                        let blocked = self.online_local_import_blocker();
                        if ui.add_enabled(blocked.is_none(), egui::Button::new("Bulk Add Nodes by Coordinates…"))
                            .on_hover_text("Preview and add sites that use existing shared radio systems and groups.")
                            .on_disabled_hover_text(blocked.unwrap_or_default()).clicked()
                        {
                            self.request_online_local_import(ui.ctx());
                            ui.close();
                        }
                    } else if ui.button("Bulk Add Nodes by Coordinates…").on_hover_text("Extract multiple configured nodes from pasted text or tables.").clicked() { self.show_bulk_add_nodes_dialog = true; ui.close(); }
                    if ui.add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Radio Systems Manager")).on_hover_text("Manage shared RF profiles used by network nodes.").on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG).clicked() { self.show_systems_manager = true; ui.close(); }
                    if ui.add_enabled(self.can_edit_shared_catalog(), egui::Button::new("Node Groups Manager…")).on_hover_text("Create, rename, color, filter, batch-toggle, or delete node groups.").on_disabled_hover_text(super::windows::PUBLISHER_ONLY_CATALOG).clicked() { self.show_node_groups_window = true; ui.close(); }
                    ui.separator();
                    self.menu_command_button(ui, Command::SelectAll, "Select All Non-Hidden Nodes", "Replace the selection with every non-hidden network node across the whole network, including disabled nodes and nodes outside the map view.", None);
                    self.menu_command_button(ui, Command::SelectWithinView, "Select Non-Hidden Nodes in Map View", "Replace the selection with non-hidden network nodes inside the viewport, including disabled nodes.", None);
                    self.menu_command_button(ui, Command::Delete, "Delete Selected Nodes", "Remove the selected nodes and their links. Multiple nodes require confirmation; the change can be undone.", None);
                    ui.separator();
                    self.menu_command_button(ui, Command::Search, "Search…", "Open and focus Search for network nodes, locations, and cached FCC records.", None);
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
                                self.show_best_unit_palette_window = true;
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
                            &mut self.show_independent_paths,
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
                        self.map_guide.reopen(None);
                        ui.close();
                    }
                }).response.on_hover_text("Change map labels, colors, overlays, and framing.");
                if advanced {
                    ui.menu_button("Analysis", |ui| {
                        self.show_analysis_menu(ui);
                    }).response.on_hover_text("Recalculate results and analyze network health, routes, service, and site planning.");
                }
                ui.menu_button("Settings", |ui| {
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
                        self.show_fade_margin_window = true;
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
                        self.show_network_frequency_window = true;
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
                            self.show_ambient_noise_window = true;
                            ui.close();
                        }
                        ui.separator();
                        ui.weak("Data Sources");
                        if ui
                            .button("Terrain & Geodata Settings")
                            .on_hover_text("Configure terrain data sources and disk budgets.")
                            .clicked()
                        {
                            self.show_terrain_settings_window = true;
                            ui.close();
                        }
                        if ui
                            .button("Land Cover Settings")
                            .on_hover_text("Configure land cover data sources and their effects on propagation.")
                            .clicked()
                        {
                            self.show_land_cover_settings = true;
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
                            self.show_best_unit_palette_window = true;
                            ui.close();
                        }
                    }
                    ui.separator();
                    ui.weak("Application Operation");
                    let mut offline = self.terrain_manager.download_control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline;
                    if ui
                        .checkbox(&mut offline, "Work Offline")
                        .on_hover_text(
                            "Prevent new data requests, including basemap tiles and geocoding. \
                             Tracked downloads pause at their next checkpoint. Cached data stays available.",
                        )
                        .changed()
                    {
                        self.set_work_offline(offline);
                    }
                    if !advanced {
                        let busy = self.is_calculating || self.is_calculating_coverage;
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
                            .add_enabled(self.propagation_settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice, egui::Checkbox::new(&mut use_gpu, "Use Real-Time GPU Drag Preview"))
                            .on_hover_text(
                                "Use the fast legacy GPU approximation while dragging nodes. It is available only with ITM; terrain diffraction uses its CPU path.",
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
                        self.map_guide.reopen(None);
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

    /// The Fade Margin Settings window: link-visibility and SNR color-band thresholds. Edits write
    /// straight into the network config and are recorded as one undoable settings change.
    pub(crate) fn show_fade_margin_settings(&mut self, ui: &mut egui::Ui) {
        // Fade Margin Settings Dialog
        if self.show_fade_margin_window {
            super::interface_level::with_level(
                self.surface_level(crate::app::UiSurface::FadeMarginSettings),
                || {
                    let advanced =
                        super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                    let mut open = self.show_fade_margin_window;
                    let mut coverage_changed = false;
                    // These sliders write straight into the network config, so the
                    // settings an undo has to restore are read before any of them run.
                    let settings_before = crate::app::NetworkSettings::capture(&self.mesh);
                    let mut settings_changed = false;
                    window_layout::fit_to_contents(
                egui::Window::new("Fade Margin Settings")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(440.0)
                    .resizable(true),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| {
                    window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::FadeMargin);
                    ui.label("Choose which links are visible and how coverage signal strength is colored. Fade margin is the predicted signal level above the effective noise floor, in decibels (dB); higher values mean more headroom.");
                    ui.add_space(5.0);

                    ui.add(
                        crate::app::ui::slider(&mut self.global_snr_threshold, -20.0..=50.0)
                            .step_by(1.0)
                            .text("Visible Link Threshold (dB)"),
                    )
                    .on_hover_text(
                        "Show links only when their predicted fade margin meets this value. Raise it to focus on stronger links; lower it to include weaker links. This does not change the coverage color thresholds below or any radio's transmit power.",
                    );
                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    if ui.checkbox(&mut self.mesh.config.smooth_coverage_colors, "Smooth coverage colors")
                        .on_hover_text("Blend fade-margin colors on the map and in exports. Turn off for distinct color bands. Coverage grades and counts stay the same.")
                        .changed()
                    {
                        coverage_changed = true;
                        settings_changed = true;
                    }
                    ui.add_space(5.0);

                    // The three band sliders edit local copies (each bounded by its neighbours, so
                    // Marginal <= Fair <= Good) and commit on release, because a commit re-runs coverage.
                    let mut s_good = self.mesh.config.snr_color_good;
                    let mut s_fair = self.mesh.config.snr_color_fair;
                    let mut s_marg = self.mesh.config.snr_color_marginal;

                    let slider1 = ui
                        .add(
                            crate::app::ui::slider(&mut s_good, s_fair..=40.0)
                                .step_by(1.0)
                                .text("Good (dB)"),
                        )
                        .on_hover_text(
                            "Set the fade margin needed for a cell to count as Good. Raising it can reduce the area and population counted in that band.",
                        );
                    let slider2 = ui
                        .add(
                            crate::app::ui::slider(&mut s_fair, s_marg..=s_good)
                                .step_by(1.0)
                                .text("Fair (dB)"),
                        )
                        .on_hover_text(
                            "Set the fade margin needed for a cell to count as Fair. If Fair equals Good, there is no separate Fair band.",
                        );
                    let slider3 = ui
                        .add(
                            crate::app::ui::slider(&mut s_marg, -30.0..=s_fair)
                                .step_by(1.0)
                                .text("Marginal (dB)"),
                        )
                        .on_hover_text(
                            "Cells above this fade margin and below Fair count as Marginal. Redundancy and Unique Coverage also use this cutoff to decide which sites serve a cell.",
                        );

                    if slider1.drag_stopped() || (slider1.changed() && !slider1.dragged()) {
                        self.mesh.config.snr_color_good = s_good;
                        coverage_changed = true;
                        settings_changed = true;
                    }
                    if slider2.drag_stopped() || (slider2.changed() && !slider2.dragged()) {
                        self.mesh.config.snr_color_fair = s_fair;
                        coverage_changed = true;
                        settings_changed = true;
                    }
                    if slider3.drag_stopped() || (slider3.changed() && !slider3.dragged()) {
                        self.mesh.config.snr_color_marginal = s_marg;
                        coverage_changed = true;
                        settings_changed = true;
                    }

                    if advanced {
                        ui.add_space(5.0);
                        ui.separator();
                        ui.add_space(5.0);
                        ui.label(egui::RichText::new("Best Unit").strong());
                        ui.add_space(5.0);

                        let mut s_best = self.mesh.config.best_unit_threshold;
                        let slider4 = ui
                            .add(
                                crate::app::ui::slider(&mut s_best, -30.0..=40.0)
                                    .step_by(1.0)
                                    .text("Best Unit Threshold (dB)"),
                            )
                            .on_hover_text(
                                "Set the fade margin a site needs to qualify in Best Unit coverage. Raising it excludes weaker coverage. Good, Fair, and Marginal are set separately.",
                            );
                        if slider4.drag_stopped() || (slider4.changed() && !slider4.dragged()) {
                            self.mesh.config.best_unit_threshold = s_best;
                            coverage_changed = true;
                            settings_changed = true;
                        }
                    }
                    });
                });
                    self.show_fade_margin_window = open;
                    if settings_changed {
                        let after = crate::app::NetworkSettings::capture(&self.mesh);
                        self.push_command(NetworkCommand::SettingsChanged {
                            before: settings_before,
                            after,
                        });
                    }
                    if coverage_changed {
                        self.save_network();
                        self.trigger_coverage_for_selection(ui.ctx(), false);
                    }
                },
            );
        }
    }

    /// The Network Frequency window. Changing the frequency invalidates every propagation result,
    /// so on release it saves the network and restarts both coverage and link calculation.
    pub(crate) fn show_network_frequency_settings(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.show_network_frequency_window = false;
            self.frequency_draft = None;
            return;
        }
        if self.show_network_frequency_window {
            let mut open = self.show_network_frequency_window;
            let mut frequency_changed = false;
            let epoch = self.network_document.epoch;
            let applied = self.mesh.frequency_mhz;
            let mut frequency = self
                .frequency_draft
                .take()
                .filter(|&(draft_epoch, baseline, _)| draft_epoch == epoch && baseline == applied)
                .map_or(applied, |(_, _, value)| value);
            window_layout::fit_to_contents(
                egui::Window::new("Network Frequency")
                    .default_width(480.0)
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body(ui, |ui| {
                    ui.label(
                        "This frequency is used by network-wide link and coverage propagation calculations.",
                    );
                    let response = ui
                        .add(
                            crate::app::ui::slider(&mut frequency, 1.0..=6000.0)
                                .step_by(1.0)
                                .logarithmic(true)
                                .text("Frequency (MHz)"),
                        )
                        .on_hover_text(
                            "Operating frequency in megahertz. Higher frequencies have greater free-space path loss and generally less terrain diffraction.",
                        );
                    if response.dragged() {
                        self.frequency_draft = Some((epoch, applied, frequency));
                    } else {
                        frequency_changed = response.drag_stopped() || response.changed();
                    }
                });
            });
            self.show_network_frequency_window = open;
            if !open {
                self.frequency_draft = None;
            }

            if frequency_changed && frequency != applied {
                let settings_before = crate::app::NetworkSettings::capture(&self.mesh);
                self.mesh.frequency_mhz = frequency;
                let after = crate::app::NetworkSettings::capture(&self.mesh);
                self.push_command(NetworkCommand::SettingsChanged {
                    before: settings_before,
                    after,
                });
                self.save_network();
                self.trigger_coverage_for_selection(ui.ctx(), false);
                self.trigger_recalculation(ui.ctx(), None);
            }
        } else {
            self.frequency_draft = None;
        }
    }

    /// Window for configuring network-wide ambient noise modeling parameters.
    ///
    /// Exposes controls for:
    /// - Enabling/disabling in-band traffic modeling on shared ISM/SRD allocations.
    /// - Setting per-band urban traffic congestion seeds (in dB above thermal kTB).
    /// - Setting adjacent-band receiver desensitization from out-of-band high-power transmitters.
    /// - Tuning population density weighting (WorldPop) vs satellite land cover (NLCD/Copernicus).
    ///
    /// Changes are tracked in undo history via `NetworkCommand::SettingsChanged`, persisted to the
    /// active network file, and invalidate cached coverage and site finder calculations.
    pub(crate) fn show_ambient_noise_settings(&mut self, ui: &mut egui::Ui) {
        if self.show_ambient_noise_window {
            let mut open = self.show_ambient_noise_window;
            let mut settings_changed = false;
            let settings_before = crate::app::NetworkSettings::capture(&self.mesh);

            window_layout::fit_to_contents(
                egui::Window::new("Ambient Noise Settings")
                    .open(&mut open)
                    .collapsible(false)
                    .default_width(540.0)
                    .min_width(440.0),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Noise);
                    ui.label(
                        "Tune environmental noise floor models, unlicensed in-band traffic seeds, and receiver desense.",
                    )
                    .on_hover_text(
                        "Ambient noise directly affects receiver sensitivity and required link SNR. \
                         Adjust these parameters to reflect measured RF spectrum conditions in your deployment area.",
                    );
                    ui.add_space(5.0);

                    // 1. Shared band in-band traffic modeling enable checkbox
                    let mut occupancy_enabled =
                        self.mesh.config.ambient_noise.shared_band_occupancy_enabled;
                    if ui
                        .checkbox(
                            &mut occupancy_enabled,
                            "Model in-band traffic on shared/unlicensed bands",
                        )
                        .on_hover_text(
                            "Simulates aggregate channel activity from other unlicensed devices (e.g., LoRa nodes, \
                             weather stations, smart meters) sharing the band.\n\n\
                             • Enabled: Adds a noise floor penalty scaled by local urbanization and population density.\n\
                             • Disabled: Assumes an unoccupied channel with only ITU-R P.372 environmental noise and \
                               adjacent-band desensitization.",
                        )
                        .changed()
                    {
                        self.mesh.config.ambient_noise.shared_band_occupancy_enabled =
                            occupancy_enabled;
                        settings_changed = true;
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 2. Per-band in-band traffic occupancy seeds
                    ui.label(
                        egui::RichText::new("In-Band Traffic Seeds (Occupancy Reference)").strong(),
                    )
                    .on_hover_text(
                        "Reference traffic congestion level (in dB above thermal kTB) encountered at maximum urban \
                         density (index = 1.0). In rural areas, the actual noise addition scales down toward zero.",
                    );
                    ui.small(
                        "Congestion headroom in dB above kTB at density index 1.0 (dense urban).",
                    );
                    ui.add_space(3.0);

                    for band in crate::engine::ambient_noise::SHARED_SPECTRUM_BANDS {
                        let band_label = band.label;
                        let default_val = band.occupancy_reference_db;
                        let mut current_val = self
                            .mesh
                            .config
                            .ambient_noise
                            .shared_band_occupancy_db
                            .get(band_label)
                            .copied()
                            .unwrap_or(default_val);

                        ui.horizontal(|ui| {
                            let slider = ui
                                .add(
                                    crate::app::ui::slider(&mut current_val, 0.0..=30.0)
                                        .step_by(0.5)
                                        .text(format!(
                                            "{} ({:.1}–{:.1} MHz)",
                                            band_label, band.low_mhz, band.high_mhz
                                        )),
                                )
                                .on_hover_text(format!(
                                    "In-band traffic occupancy reference for {} ({:.1}–{:.1} MHz) in dB above thermal noise (kTB) \
                                     at dense urban density (index 1.0).\n\n\
                                     • Higher values: simulate heavier channel congestion, raising the noise floor and shrinking receiver coverage.\n\
                                     • Lower values: simulate quieter spectrum conditions.\n\
                                     • Default: {:.1} dB (factory calibrated for typical regional deployments).\n\n\
                                     Tune this value against field spectrum analyzer or RSSI measurements if your local band is quieter or more congested.",
                                    band_label, band.low_mhz, band.high_mhz, default_val
                                ));

                            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                                self.mesh
                                    .config
                                    .ambient_noise
                                    .shared_band_occupancy_db
                                    .insert(band_label.to_string(), current_val);
                                settings_changed = true;
                            }

                            let is_modified = (current_val - default_val).abs() > 0.01;
                            ui.add_enabled_ui(is_modified, |ui| {
                                if ui
                                    .button("Reset")
                                    .on_hover_text(format!(
                                        "Reset {} in-band occupancy reference back to the default {:.1} dB above kTB.",
                                        band_label, default_val
                                    ))
                                    .clicked()
                                {
                                    self.mesh
                                        .config
                                        .ambient_noise
                                        .shared_band_occupancy_db
                                        .insert(band_label.to_string(), default_val);
                                    settings_changed = true;
                                }
                            });
                        });
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 3. Adjacent-band receiver desense
                    ui.label(egui::RichText::new("Adjacent-Band Receiver Desense").strong())
                        .on_hover_text(
                            "Models receiver front-end selectivity degradation when operating near strong licensed transmitters (e.g., cellular base stations).",
                        );
                    let default_desense =
                        crate::engine::ambient_noise::AmbientNoiseConfig::default().adjacent_band_desense_db;
                    let mut desense = self.mesh.config.ambient_noise.adjacent_band_desense_db;
                    ui.horizontal(|ui| {
                        let slider = ui
                            .add(
                                crate::app::ui::slider(&mut desense, 0.0..=20.0)
                                    .step_by(0.5)
                                    .text("Receiver desense (dB)"),
                            )
                            .on_hover_text(
                                "Receiver front-end desensitization in dB at dense urban density (index 1.0) caused by \
                                 strong out-of-band licensed transmitters (e.g., cellular LTE/5G base stations near 900 MHz \
                                 or GSM near 868 MHz).\n\n\
                                 • 0.0 dB: Assumes ideal cavity bandpass filtering, high dynamic range front-ends, or remote \
                                   rural sites far from cellular towers.\n\
                                 • 6.0 dB (Default): Standard realistic expectation for off-the-shelf transceivers in urban \
                                   or suburban RF environments.\n\
                                 • 10.0–20.0 dB: Harsh RF environments with co-located cellular antennas or broadband commercial transmitters.",
                            );

                        if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                            self.mesh.config.ambient_noise.adjacent_band_desense_db = desense;
                            settings_changed = true;
                        }

                        let is_modified = (desense - default_desense).abs() > 0.01;
                        ui.add_enabled_ui(is_modified, |ui| {
                            if ui
                                .button("Reset")
                                .on_hover_text(format!(
                                    "Reset adjacent-band receiver desensitization back to the default {:.1} dB.",
                                    default_desense
                                ))
                                .clicked()
                            {
                                self.mesh.config.ambient_noise.adjacent_band_desense_db =
                                    default_desense;
                                settings_changed = true;
                            }
                        });
                    });

                    ui.add_space(5.0);
                    ui.separator();
                    ui.add_space(5.0);

                    // 4. Density Index & Population Blending
                    egui::CollapsingHeader::new("Advanced Density & Population Blending")
                        .id_salt("ambient_noise_density_blending")
                        .show(ui, |ui| {
                            let mut pop_blend = self.mesh.config.ambient_noise.population_blend;
                            let default_pop_blend =
                                crate::engine::ambient_noise::AmbientNoiseConfig::default().population_blend;
                            ui.horizontal(|ui| {
                                let slider = ui
                                    .add(
                                        crate::app::ui::slider(&mut pop_blend, 0.0..=1.0)
                                            .step_by(0.05)
                                            .text("Population weight"),
                                    )
                                    .on_hover_text(
                                        "Relative weighting between WorldPop human population density and satellite land cover \
                                         (NLCD/Copernicus) when determining the local 0.0–1.0 source density index:\n\n\
                                         • 0.00: Strictly use satellite land cover classification (impervious surface/developed categories).\n\
                                         • 0.20 (Default): Blends 20% population density with 80% land cover, smoothing out unpopulated \
                                           developed zones (such as highway corridors or industrial rail yards).\n\
                                         • 1.00: Strictly use human population density rasters.",
                                    );
                                if slider.drag_stopped() || (slider.changed() && !slider.dragged())
                                {
                                    self.mesh.config.ambient_noise.population_blend = pop_blend;
                                    settings_changed = true;
                                }
                                let is_modified = (pop_blend - default_pop_blend).abs() > 0.01;
                                ui.add_enabled_ui(is_modified, |ui| {
                                    if ui
                                        .button("Reset")
                                        .on_hover_text(format!(
                                            "Reset population blend weight to the default {:.2} (20% population, 80% land cover).",
                                            default_pop_blend
                                        ))
                                        .clicked()
                                    {
                                        self.mesh.config.ambient_noise.population_blend =
                                            default_pop_blend;
                                        settings_changed = true;
                                    }
                                });
                            });

                            let mut ref_density =
                                self.mesh.config.ambient_noise.population_reference_density;
                            let default_ref_density = crate::engine::ambient_noise::AmbientNoiseConfig::default()
                                .population_reference_density;
                            ui.horizontal(|ui| {
                                let slider = self.unit_system.density_slider(
                                    ui,
                                    &mut ref_density,
                                    500.0..=10_000.0,
                                    format!(
                                        "Human population density that maps to a 1.0 source density index (maximum urban congestion):\n\n• Lower values (e.g. {}): moderately dense suburbs quickly reach peak urban noise levels.\n• {} (default): suburban areas scale smoothly, with only city cores reaching full saturation.\n• Higher values (e.g. {}): dense metropolitan areas are needed to reach peak ambient noise.",
                                        self.unit_system.density(1_000.0),
                                        self.unit_system.density(default_ref_density),
                                        self.unit_system.density(6_000.0),
                                    ),
                                );
                                if slider.drag_stopped() || (slider.changed() && !slider.dragged())
                                {
                                    self.mesh
                                        .config
                                        .ambient_noise
                                        .population_reference_density = ref_density;
                                    settings_changed = true;
                                }
                                let is_modified = (ref_density - default_ref_density).abs() > 1.0;
                                ui.add_enabled_ui(is_modified, |ui| {
                                    if ui
                                        .button("Reset")
                                        .on_hover_text(format!(
                                            "Reset reference population density back to the default {}.",
                                            self.unit_system.density(default_ref_density)
                                        ))
                                        .clicked()
                                    {
                                        self.mesh
                                            .config
                                            .ambient_noise
                                            .population_reference_density = default_ref_density;
                                        settings_changed = true;
                                    }
                                });
                            });
                        })
                        .header_response
                        .on_hover_text(
                            "Fine-tune how WorldPop human population density and satellite land cover rasters combine \
                             to compute the local 0.0–1.0 urbanization density index.",
                        );

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(5.0);

                    settings_changed |= crate::app::ui::rf_settings::atmospheric_settings_ui(ui, &mut self.mesh.config.ambient_noise.atmospheric);

                    // 5. Reset All to Defaults button
                    let is_customized = self.mesh.config.ambient_noise
                        != crate::engine::ambient_noise::AmbientNoiseConfig::default();
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(is_customized, |ui| {
                            if ui
                                .button("Reset All to Defaults")
                                .on_hover_text(
                                    "Restore all ambient noise parameters (traffic seeds, receiver desensitization, and population blending) \
                                     back to their standard factory defaults.",
                                )
                                .clicked()
                            {
                                self.mesh.config.ambient_noise =
                                    crate::engine::ambient_noise::AmbientNoiseConfig::default();
                                settings_changed = true;
                            }
                        });
                    });
                }));
            self.show_ambient_noise_window = open;

            if settings_changed {
                let after = crate::app::NetworkSettings::capture(&self.mesh);
                self.push_command(NetworkCommand::SettingsChanged {
                    before: settings_before,
                    after,
                });
                self.save_network();
                // Noise floors feed every SNR, so anything derived from them is dropped and
                // links and coverage are recomputed from scratch.
                self.ambient_noise_results.clear();
                self.invalidate_site_rankings();
                self.site_finder_suppression_work.cancel();
                self.site_finder_results = std::sync::Arc::new(Default::default());
                self.site_finder_overlay_results = std::sync::Arc::new(Default::default());
                self.coverage_cache = std::sync::Arc::new(Vec::new());
                self.trigger_recalculation(ui.ctx(), None);
                self.trigger_coverage_for_selection(ui.ctx(), false);
            }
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
mod tests {
    use super::*;
    use crate::app::bulk_parse::columns::TableMapping;
    use crate::app::bulk_parse::{BulkParseManager, BulkParseStatus};
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn recent_online_titles_show_the_host_when_ambiguous() {
        use crate::{app::OnlineAccess, config::RecentNetwork};
        let west = RecentNetwork::verified(
            "west.ridgecast-online".into(),
            "Hilltop",
            "https://west.example.org",
            OnlineAccess::Edit,
        );
        let east = RecentNetwork::verified(
            "east.ridgecast-online".into(),
            "Hilltop",
            "https://east.example.org",
            OnlineAccess::Publisher,
        );
        let local = RecentNetwork::Path("projects/local.yaml".into());
        assert_eq!(
            recent_network_label(&west, std::slice::from_ref(&west)),
            "Hilltop · Can edit"
        );
        let entries = [east.clone(), west.clone(), local.clone()];
        assert_eq!(
            recent_network_label(&west, &entries),
            "Hilltop · Can edit · https://west.example.org"
        );
        assert_eq!(
            recent_network_label(&east, &entries),
            "Hilltop · Publisher · https://east.example.org"
        );
        assert_eq!(recent_network_label(&local, &entries), "local.yaml");
    }

    #[test]
    fn calculation_meters_keep_their_positions_when_readouts_change() {
        let ctx = egui::Context::default();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            let meters = |ui: &mut egui::Ui, links_active, coverage_text| {
                ui.horizontal(|ui| {
                    ui.label("Links");
                    if links_active {
                        status_progress(ui, 0.2, "20% · ~1m23s left".into());
                    } else {
                        status_readout(ui, "Calculated (8234)");
                    }
                    ui.separator();
                    ui.label("Coverage");
                    let coverage = status_progress(ui, 0.8, coverage_text).rect;
                    ui.separator();
                    ui.label("Ham links");
                    let ham_links = status_progress(ui, 0.5, "50%".into()).rect;
                    (coverage.x_range(), ham_links.x_range())
                })
                .inner
            };
            let during_links = meters(ui, true, "80% · ~159s left".into());
            let after_links = meters(ui, false, "Assembling map".into());
            assert_eq!(during_links, after_links);
        });
    }

    #[test]
    fn bulk_add_large_csv_renders_bounded_preview_and_collapsible_sections() {
        let mut csv = String::from("Name,Latitude,Longitude,Point of contact,Notes\n");
        for i in 0..2_500 {
            csv.push_str(&format!(
                "Site {i:04},{:.5},{:.5},\"Contact {i}, Team\",\"{}\"\n",
                45.0 + (i as f64) * 0.0001,
                -122.0 + (i as f64) * 0.0001,
                "wide_note_".repeat(12),
            ));
        }

        let mut mgr = BulkParseManager::default();
        mgr.text_rev += 1;
        mgr.pattern_rev += 1;
        let table = TableMapping {
            delimiter: Delimiter::Comma,
            has_header: true,
            columns: vec![
                ColumnMapping::Tag("name"),
                ColumnMapping::Tag("lat"),
                ColumnMapping::Tag("lon"),
                ColumnMapping::Attribute("Point of contact".into()),
                ColumnMapping::Attribute("Notes".into()),
            ],
        };

        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.warn_on_id_clash = true);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        let mut final_res = None;
        let mut final_rect = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        for _ in 0..250 {
            let summary = mgr.input_summary.get(&csv, mgr.text_rev).clone();
            assert!(summary.is_large);
            assert_eq!(summary.suggested_table_delimiter, Some(Delimiter::Comma));

            let status = mgr.update(BulkParseSource::Table(&table), &csv, &ctx);
            let (res, is_pending) = match &status {
                BulkParseStatus::Ready(r) => (Some(r.clone()), false),
                BulkParseStatus::Pending => (mgr.cached_result(), true),
            };

            let _ = ctx.run_test_frame(input.clone(), |ui| {
                let win_resp = window_layout::fit_to_contents(
                    egui::Window::new("Bulk Add Nodes by Coordinates")
                        .min_width(480.0)
                        .default_width(680.0)
                        .max_width((ui.ctx().content_rect().width() - 32.0).max(480.0)),
                    ui.ctx(),
                )
                .show(ui.ctx(), |ui| {
                    window_layout::scrolling_body_with_footer(
                        ui,
                        |ui| {
                            let input_title = match summary
                                .exact_line_count
                                .or_else(|| res.as_ref().map(|r| r.input_line_count))
                            {
                                Some(lines) => format!(
                                    "Input Data ({lines} lines, {})",
                                    format_byte_size(summary.byte_len)
                                ),
                                None => {
                                    format!("Input Data ({})", format_byte_size(summary.byte_len))
                                }
                            };
                            egui::CollapsingHeader::new(input_title)
                                .id_salt("bulk_add_section_input")
                                .default_open(true)
                                .show(ui, |ui| {
                                    render_bulk_large_preview(
                                        ui,
                                        &summary,
                                        res.as_ref().map(|r| r.input_line_count),
                                    );
                                });
                            let preview_title = if is_pending {
                                "Preview (Parsing…)".to_string()
                            } else if let Some(r) = &res {
                                format!("Preview ({} valid node(s))", r.valid_nodes.len())
                            } else {
                                "Preview".to_string()
                            };
                            egui::CollapsingHeader::new(preview_title)
                                .id_salt("bulk_add_section_preview")
                                .default_open(true)
                                .show(ui, |ui| {
                                    if let Some(r) = &res {
                                        ui.label(format!("Matched {}", r.valid_nodes.len()));
                                    }
                                });
                        },
                        |ui| {
                            let _ = ui.button("Add Nodes");
                        },
                    );
                });
                final_rect = win_resp.map(|w| w.response.rect);
            });

            if !is_pending && let Some(r) = res {
                final_res = Some(r);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "large CSV parse timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let res = final_res.expect("expected completed parse");
        assert_eq!(res.valid_nodes.len(), 2_500);
        let rect = final_rect.expect("window rendered");
        assert!(rect.width() <= 720.0, "window grew too wide: {rect:?}");
        assert!(
            rect.height() <= screen.height(),
            "window overflowed screen: {rect:?}"
        );
    }
}
