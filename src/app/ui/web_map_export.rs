//! Desktop workflow for publishing an interactive map.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use eframe::egui;

use super::{file_dialog, open_path, window_layout};
use crate::app::RidgeCastApp;
use crate::app::web_map_export::{
    CoverageInput, CoverageStatus, ExportScope, GoogleMapsCredentials, MAX_HTML_BYTES,
    WebMapExportError, WebMapExportEvent, WebMapExportJob, WebMapOptions, WebMapPreview,
    WebMapPreviewJob, WebMapSourceKey, WebMapWritten, start_export, start_preview,
};

#[derive(Default)]
pub(crate) struct WebMapExportDialog {
    pub(crate) open: bool,
    document_epoch: Option<u64>,
    options: WebMapOptions,
    include_google_preview: bool,
    google_credentials: GoogleMapsCredentials,
    preview_key: Option<WebMapSourceKey>,
    preview_job: Option<WebMapPreviewJob>,
    preview: Option<Result<WebMapPreview, WebMapExportError>>,
    prepared_coverage: Option<(WebMapSourceKey, Arc<CoverageInput>)>,
    picker: Option<DestinationPicker>,
    destination: Option<ApprovedDestination>,
    job: Option<ActiveExport>,
    result: Option<Result<WebMapWritten, WebMapExportError>>,
    action_error: Option<String>,
}

struct ExportDocument {
    epoch: u64,
    network_path: Option<PathBuf>,
}

impl ExportDocument {
    fn matches(&self, epoch: u64, network_path: Option<&Path>) -> bool {
        self.epoch == epoch && self.network_path.as_deref() == network_path
    }
}

struct DestinationPicker {
    document: ExportDocument,
    inputs: WebMapSourceKey,
}

struct ApprovedDestination {
    document: ExportDocument,
    path: PathBuf,
}

struct ActiveExport {
    worker: WebMapExportJob,
    destination: PathBuf,
    progress: String,
    profile_counts: (usize, usize),
    cancel_requested: bool,
}

#[derive(Default)]
struct DialogActions {
    options_changed: bool,
    choose_file: bool,
    export: bool,
    export_another: bool,
    close: bool,
}

fn size_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

fn proposed_filename(network_path: Option<&Path>) -> String {
    let stem = network_path
        .and_then(Path::file_stem)
        .and_then(|name| name.to_str())
        .unwrap_or("ridgecast");
    format!("{stem}-map.html")
}

impl RidgeCastApp {
    pub(crate) fn show_web_map_export_dialog(&mut self, ctx: &egui::Context) {
        self.poll_web_map_picker(ctx);
        let state = &mut self.web_map_export;
        state.poll_export(ctx);
        let epoch = self.network_document.epoch;
        state.clear_changed_destination(epoch, self.current_network_path.as_deref());
        if state.document_epoch != Some(epoch) {
            state.document_epoch = Some(epoch);
            state.options = WebMapOptions::default();
            state.include_google_preview = false;
            state.google_credentials = GoogleMapsCredentials::default();
            state.invalidate_preview();
            state.prepared_coverage = None;
        }
        if !state.open {
            state.invalidate_preview();
            state.prepared_coverage = None;
            return;
        }
        if state.job.is_none() && !matches!(state.result, Some(Ok(_))) {
            let key = WebMapSourceKey::capture(self, &self.web_map_export.options);
            self.refresh_web_map_preview(ctx, key);
        }

        let can_use_selection = !self.selected_nodes.is_empty();
        let state = &mut self.web_map_export;
        let mut actions = DialogActions::default();
        let mut open = state.open;
        window_layout::fit_to_contents(
            egui::Window::new("Export Interactive Map")
                .open(&mut open)
                .default_width(510.0)
                .max_width((ctx.content_rect().width() - 28.0).max(200.0))
                .collapsible(false),
            ctx,
        )
        .show(ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                state.show_result(ui);
                if state.job.is_some() {
                    state.show_progress(ui);
                } else if !matches!(state.result, Some(Ok(_))) {
                    state.show_configuration(ui, can_use_selection, &mut actions);
                }
                if let Some(error) = &state.action_error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                ui.separator();
                state.show_actions(ui, &mut actions);
            });
        });
        state.open = open && !actions.close;
        if !state.open {
            state.invalidate_preview();
            state.prepared_coverage = None;
            return;
        }
        if actions.export_another {
            state.result = None;
            state.action_error = None;
            state.options.custom_fields.clear();
            ctx.request_repaint();
        }
        if actions.options_changed {
            state.invalidate_preview();
            ctx.request_repaint();
        }
        if actions.choose_file {
            self.choose_web_map_file(ctx);
        }
        if actions.export {
            self.begin_web_map_export(ctx);
        }
    }

    fn refresh_web_map_preview(&mut self, ctx: &egui::Context, key: WebMapSourceKey) {
        if self.web_map_export.preview_key.as_ref() != Some(&key) {
            let options = self.web_map_export.options.clone();
            let coverage = self.web_map_export.coverage_for(&key);
            let capture = options.capture(self, &key, coverage);
            let state = &mut self.web_map_export;
            state.preview_job = Some(start_preview(capture, options, ctx.clone()));
            state.preview_key = Some(key);
            state.preview = None;
        }
        self.web_map_export.poll_preview();
    }

    fn choose_web_map_file(&mut self, ctx: &egui::Context) {
        let key = WebMapSourceKey::capture(self, &self.web_map_export.options);
        let document = ExportDocument {
            epoch: self.network_document.epoch,
            network_path: self.current_network_path.clone(),
        };
        let state = &mut self.web_map_export;
        let previous_choice = state
            .destination
            .as_ref()
            .map(|choice| choice.path.as_path());
        let network_path = self.current_network_path.as_deref();
        let filename = previous_choice
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map_or_else(|| proposed_filename(network_path), str::to_owned);
        let parent = previous_choice
            .or(network_path)
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        state.action_error = None;
        if file_dialog::request(ctx, picker_id(), move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Choose an interactive map file")
                .add_filter("Interactive Map (HTML)", &["html"])
                .set_file_name(filename);
            if let Some(parent) = parent {
                dialog = dialog.set_directory(parent);
            }
            dialog.save_file()
        }) {
            state.picker = Some(DestinationPicker {
                document,
                inputs: key,
            });
        } else {
            state.action_error = Some("Could not open the interactive map file picker.".into());
        }
    }

    fn poll_web_map_picker(&mut self, ctx: &egui::Context) {
        let Some(answer) = file_dialog::take(ctx, picker_id()) else {
            return;
        };
        let (Some(picker), Some(path)) = (self.web_map_export.picker.take(), answer) else {
            return;
        };
        if !picker.document.matches(
            self.network_document.epoch,
            self.current_network_path.as_deref(),
        ) || picker.inputs != WebMapSourceKey::capture(self, &self.web_map_export.options)
        {
            self.web_map_export.destination = None;
            self.web_map_export.action_error = Some(
                "The network, selection, or settings changed while the file picker was open. Review the updated export and choose a file again."
                    .into(),
            );
        } else if !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("html"))
        {
            self.web_map_export.action_error =
                Some("Choose a filename ending in .html so it opens in a browser.".into());
        } else {
            self.web_map_export.destination = Some(ApprovedDestination {
                document: picker.document,
                path,
            });
            self.web_map_export.action_error = None;
        }
    }

    fn begin_web_map_export(&mut self, ctx: &egui::Context) {
        let options = self.web_map_export.options.clone();
        let key = WebMapSourceKey::capture(self, &options);
        if self.web_map_export.preview_key.as_ref() != Some(&key) {
            self.web_map_export.action_error =
                Some("The export inputs changed. Review the updated preview and try again.".into());
            ctx.request_repaint();
            return;
        }
        let Some(destination) = self.web_map_export.take_approved_destination(
            self.network_document.epoch,
            self.current_network_path.as_deref(),
        ) else {
            return;
        };
        let coverage = self.web_map_export.coverage_for(&key);
        let capture = options.capture(self, &key, coverage);
        let google_credentials = self
            .web_map_export
            .include_google_preview
            .then(|| std::mem::take(&mut self.web_map_export.google_credentials));
        let worker = start_export(
            capture,
            options,
            google_credentials,
            destination.clone(),
            ctx.clone(),
        );
        let state = &mut self.web_map_export;
        state.result = None;
        state.action_error = None;
        state.invalidate_preview();
        state.job = Some(ActiveExport {
            worker,
            destination,
            progress: "Preparing interactive map…".into(),
            profile_counts: (0, 0),
            cancel_requested: false,
        });
    }
}

fn picker_id() -> egui::Id {
    egui::Id::new("interactive-map-destination")
}

impl WebMapExportDialog {
    fn clear_changed_destination(&mut self, epoch: u64, network_path: Option<&Path>) {
        if self
            .destination
            .as_ref()
            .is_some_and(|choice| !choice.document.matches(epoch, network_path))
        {
            self.destination = None;
            self.action_error = Some(
                "The network was renamed or replaced. Choose a file for the current network."
                    .into(),
            );
        }
    }

    fn take_approved_destination(
        &mut self,
        epoch: u64,
        network_path: Option<&Path>,
    ) -> Option<PathBuf> {
        self.clear_changed_destination(epoch, network_path);
        self.destination.take().map(|choice| choice.path)
    }

    fn invalidate_preview(&mut self) {
        self.preview_key = None;
        self.preview_job = None;
        self.preview = None;
    }

    fn coverage_for(&self, key: &WebMapSourceKey) -> Option<Arc<CoverageInput>> {
        self.prepared_coverage
            .as_ref()
            .filter(|(prepared_key, _)| prepared_key == key)
            .map(|(_, coverage)| Arc::clone(coverage))
    }

    fn poll_preview(&mut self) {
        let Some(preview) = &self.preview_job else {
            return;
        };
        let result = match preview.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(WebMapExportError::Failed(
                "The interactive map estimate stopped unexpectedly. Reopen the dialog to try again."
                    .into(),
            )),
        };
        self.preview_job = None;
        if let Ok(preview) = &result
            && let Some(coverage) = &preview.prepared_coverage
            && let Some(key) = &self.preview_key
        {
            self.prepared_coverage = Some((key.clone(), Arc::clone(coverage)));
        }
        self.preview = Some(result);
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.job else {
            return;
        };
        // Each export owns its receiver. Dropping it retires the worker's remaining events.
        for _ in 0..128 {
            let result = match job.worker.receiver.try_recv() {
                Ok(WebMapExportEvent::Progress {
                    message,
                    completed_links,
                    total_links,
                }) => {
                    job.progress = message;
                    job.profile_counts = (completed_links, total_links);
                    continue;
                }
                Ok(WebMapExportEvent::Complete(result)) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(WebMapExportError::Failed(
                    "The interactive map export worker stopped unexpectedly.".into(),
                )),
            };
            self.job = None;
            self.result = Some(result);
            return;
        }
        ctx.request_repaint();
    }

    fn show_configuration(
        &mut self,
        ui: &mut egui::Ui,
        can_use_selection: bool,
        actions: &mut DialogActions,
    ) {
        ui.label("Share one HTML file that opens in a web browser.");
        ui.small("Sites, links, coverage, and profiles you include work offline. The background map needs an internet connection.");
        ui.separator();

        let picking = self.picker.is_some();
        ui.add_enabled_ui(!picking, |ui| {
            self.show_google_configuration(ui);
            ui.strong("Sites to share");
            ui.horizontal_wrapped(|ui| {
                actions.options_changed |= ui
                    .radio_value(&mut self.options.scope, ExportScope::Visible, "All visible sites")
                    .on_hover_text("Share every site whose Hidden setting is off, including sites outside the current map view, disabled sites, and markers. Check Sites included before saving.")
                    .changed();
                actions.options_changed |= ui
                    .add_enabled_ui(can_use_selection, |ui| {
                        ui.radio_value(&mut self.options.scope, ExportScope::Selected, "Selected sites")
                            .on_hover_text("Share only sites you selected on the map or in the network panel whose Hidden setting is off. A calculated link needs both endpoints in the export. Check Sites included before saving.")
                            .on_disabled_hover_text("Select one or more sites on the map or in the network panel first.")
                    })
                    .inner
                    .changed();
            });
            ui.small("Shared sites include coordinates and available radio details. Anyone with the file can read them.");
            ui.add_space(5.0);
            actions.options_changed |= ui
                .checkbox(&mut self.options.include_coverage, "Include RF coverage")
                .on_hover_text("Include a map colored by which site serves each area best and a fade-margin layer for each enabled radio. Readers can select a site to see only its coverage or clear that selection to see the whole network.")
                .changed();
            if self.options.include_coverage
                && let Some(Ok(preview)) = &self.preview
                && matches!(preview.coverage_status, CoverageStatus::Included)
            {
                ui.indent("web-map-coverage-detail", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Coverage detail");
                        actions.options_changed |= ui
                            .radio_value(&mut self.options.reduced_detail, false, "Full")
                            .on_hover_text("Use more pixels so the coverage stays clearer when readers zoom in. A large area can exceed the file size limit.")
                            .changed();
                        actions.options_changed |= ui
                            .radio_value(&mut self.options.reduced_detail, true, "Reduced")
                            .on_hover_text("Use fewer pixels for a smaller file. Coverage looks less sharp when readers zoom in. The radio calculation stays the same.")
                            .changed();
                    });
                });
            }
            actions.options_changed |= ui
                .checkbox(&mut self.options.include_profiles, "Prepare link profiles")
                .on_hover_text("Include charts showing terrain and clearance along the links. Preparing the charts can download terrain using your app settings. Turn this off for a smaller, faster export that keeps the link lines and their calculated results.")
                .changed();
            if self.options.include_coverage || self.options.include_profiles {
                ui.small("Preparing coverage and profiles may download terrain using your app settings.");
            }
            self.show_custom_fields(ui, actions);
        });

        ui.separator();
        ui.strong("Map contents");
        if actions.options_changed {
            ui.spinner();
            ui.label("Updating the file size estimate…");
        } else {
            self.show_estimate(ui);
        }
        ui.separator();
        ui.strong("Destination");
        if let Some(choice) = &self.destination {
            ui.label(choice.path.display().to_string()).on_hover_text(
                "Export map writes one HTML file to this location. Use Change file to save a separate copy.",
            );
        } else {
            ui.weak("Choose where to save the HTML file.");
        }
    }

    fn show_custom_fields(&mut self, ui: &mut egui::Ui, actions: &mut DialogActions) {
        let Some(Ok(preview)) = &self.preview else {
            return;
        };
        if preview.custom_fields.is_empty() {
            return;
        }
        let fields = &preview.custom_fields;
        let selected = &mut self.options.custom_fields;
        let count = selected.intersection(fields).count();
        egui::CollapsingHeader::new(format!("Custom site fields ({count} selected)"))
            .id_salt("web-map-custom-fields")
            .show(ui, |ui| {
                ui.small("Anyone with the file can read the extra fields you choose here.");
                egui::ScrollArea::vertical()
                    .id_salt("web-map-custom-field-list")
                    .max_height(140.0)
                    .show_rows(ui, ui.spacing().interact_size.y, fields.len(), |ui, rows| {
                        for name in fields.iter().skip(rows.start).take(rows.len()) {
                            ui.push_id(name, |ui| {
                                let mut enabled = selected.contains(name);
                                if ui
                                    .checkbox(&mut enabled, name)
                                    .on_hover_text(format!("Share each exported site's value for {name} in the browser and HTML file."))
                                    .changed()
                                {
                                    if enabled {
                                        selected.insert(name.clone());
                                    } else {
                                        selected.remove(name);
                                    }
                                    actions.options_changed = true;
                                }
                            });
                        }
                    });
            })
            .header_response
            .on_hover_text("Choose which project-specific fields to show in shared site details. Fields start unchecked.");
    }

    fn show_estimate(&self, ui: &mut egui::Ui) {
        let preview = match &self.preview {
            Some(Ok(preview)) => preview,
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                return;
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if self.options.include_coverage {
                        "Preparing coverage and estimating file size…"
                    } else {
                        "Estimating map contents and file size…"
                    });
                });
                return;
            }
        };

        ui.label(format!(
            "{} sites · {} link pairs · {} calculated directions",
            preview.site_count, preview.pair_count, preview.link_count
        ))
        .on_hover_text("The map draws one line per pair and shows each available direction's stored radio result separately.");
        if !preview.site_labels.is_empty() {
            show_site_list(
                ui,
                "Sites included",
                &preview.site_labels,
                "Check the names and coordinates of the sites that will be saved. Coordinates are latitude, then longitude.",
                false,
            );
        }
        match preview.coverage_status {
            CoverageStatus::Disabled => {
                ui.label("This export will omit RF coverage. Include RF coverage is off.");
            }
            CoverageStatus::Absent => {
                ui.label("This export has no enabled radios to calculate coverage for. Disabled sites and markers can still appear on the map.");
            }
            CoverageStatus::Mismatch => {
                ui.label("The completed coverage did not match the radios in this export. Reopen this window to prepare coverage again.");
            }
            CoverageStatus::Included => {
                ui.label(format!("RF coverage · Best serving site and individual fade margins · {} grid cells", preview.coverage_cells))
                    .on_hover_text("Without a selected site, colors identify the best serving radio. Selecting a site shows how far its predicted signal is above the level needed for reception.");
                if let Some(site) = &preview.initial_site_name {
                    ui.label(format!("Opens with {site} selected."))
                        .on_hover_text("The HTML opens with this site’s details and coverage. Clear the desktop selection before exporting to open with best serving site coverage.");
                }
                if !preview.coverage_contributors.is_empty() {
                    show_site_list(
                        ui,
                        "Coverage contributors",
                        &preview.coverage_contributors,
                        "These sites contributed to the coverage calculation. Sites included lists everyone whose details will be shared.",
                        preview.coverage_contributors.len() <= 3,
                    );
                }
            }
        }
        if preview.site_count == 0 {
            ui.label("No sites qualify. Add or unhide a site, or choose a different scope.");
            return;
        }
        if let Some(limit) = &preview.coverage_limit {
            ui.colored_label(ui.visuals().warn_fg_color, limit);
            ui.label(
                "Try Reduced coverage detail, share fewer sites, or turn off Include RF coverage.",
            );
            return;
        }
        let min = size_label(preview.estimated_min_bytes);
        let max = size_label(preview.estimated_max_bytes);
        let size = if min == max {
            min
        } else {
            format!("{min}–{max}")
        };
        let limit = size_label(MAX_HTML_BYTES);
        ui.label(format!("Estimated HTML file size · {size}"))
            .on_hover_text(format!("Includes the viewer, exported site and link data, and all included coverage layers. RidgeCast estimates terrain charts before preparing them, so the actual file size can vary. The limit is {limit}."));
        if preview.estimated_max_bytes > MAX_HTML_BYTES {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("The final file could exceed the {limit} limit."),
            );
            ui.small("Use fewer sites, reduce coverage detail, or turn off link profiles to make the file smaller.");
        }
    }

    fn show_progress(&mut self, ui: &mut egui::Ui) {
        let Some(job) = &mut self.job else {
            return;
        };
        ui.label(job.destination.display().to_string());
        let (completed, total) = job.profile_counts;
        if job.cancel_requested {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Canceling export…");
            });
        } else if total > 0 {
            ui.add(
                egui::ProgressBar::new((completed as f32 / total as f32).clamp(0.0, 1.0))
                    .text(format!("{} · {completed} / {total}", job.progress)),
            )
            .on_hover_text("Progress preparing terrain profiles for the shared links.");
        } else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&job.progress);
            });
        }
    }

    fn show_result(&mut self, ui: &mut egui::Ui) {
        let Some(result) = &self.result else {
            return;
        };
        match result {
            Ok(written) => {
                ui.strong("Map exported");
                ui.label(written.path.display().to_string());
                ui.label(format!(
                    "{} sites · {} link pairs · {} calculated directions",
                    written.site_count, written.pair_count, written.link_count,
                ));
                if written.coverage_cells > 0 {
                    ui.label(format!(
                        "{} RF coverage cells included",
                        written.coverage_cells
                    ));
                }
                ui.label(format!("HTML file size · {}", size_label(written.bytes)))
                    .on_hover_text(format!("Actual file size is {} bytes.", written.bytes));
                if written.profile_count > 0 || written.unavailable_profiles > 0 {
                    ui.label(format!(
                        "{} link profiles ready · {} unavailable",
                        written.profile_count, written.unavailable_profiles
                    ));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("Open map")
                        .on_hover_text("Open the completed HTML map in your default browser.")
                        .clicked()
                    {
                        self.action_error =
                            open_path::open_file_async(ui.ctx(), &written.path).err();
                    }
                    if ui
                        .button("Open containing folder")
                        .on_hover_text("Find the saved HTML file in your system's file manager.")
                        .clicked()
                    {
                        self.action_error =
                            open_path::reveal_in_folder_async(ui.ctx(), &written.path).err();
                    }
                });
            }
            Err(WebMapExportError::Canceled) => {
                ui.label("Export canceled. Any earlier file at that destination was kept.");
                ui.separator();
            }
            Err(error) => {
                ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                ui.separator();
            }
        }
    }

    fn show_google_configuration(&mut self, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.include_google_preview, "Include Google Maps preview")
            .on_hover_text("Replace the live OpenFreeMap background with a separate, fixed Google preview. The interactive map uses a plain background. The Google image loads only on the approved HTTPS website.");
        if self.include_google_preview {
            ui.indent("google-preview-configuration", |ui| {
                ui.small("The interactive map uses a plain background. A file opened from disk still shows its sites, coverage, and charts. To load the Google image, host the HTML on the HTTPS website allowed by the API key.");
                ui.add(egui::TextEdit::singleline(&mut self.google_credentials.api_key)
                    .password(true).hint_text("Maps Static API key"))
                    .on_hover_text("Use a key from your billing-enabled Google Cloud project's Credentials page. Anyone with the exported HTML can read the key. Restrict it to Maps Static API and the HTTPS address that will host the file.");
                ui.add(egui::TextEdit::singleline(&mut self.google_credentials.signing_secret)
                    .password(true).hint_text("URL signing secret"))
                    .on_hover_text("Find the URL signing secret in Maps Static API Credentials. RidgeCast uses it to sign the image request and keeps the secret out of the HTML.");
                ui.checkbox(&mut self.google_credentials.satellite, "Satellite imagery")
                    .on_hover_text("Use Google's satellite imagery. Clear this option to use the road map.");
            });
        } else {
            self.google_credentials = GoogleMapsCredentials::default();
        }
        ui.separator();
    }

    fn show_actions(&mut self, ui: &mut egui::Ui, actions: &mut DialogActions) {
        ui.horizontal_wrapped(|ui| {
            if let Some(job) = &mut self.job {
                if ui.add_enabled(!job.cancel_requested, egui::Button::new("Cancel export"))
                    .on_hover_text("Stop the export while RidgeCast is preparing or saving the file. If the job reports cancellation, any previous file at this location is kept.")
                    .on_disabled_hover_text("Waiting for the export to stop.")
                    .clicked()
                {
                    job.worker.cancel();
                    job.cancel_requested = true;
                }
            } else if matches!(self.result, Some(Ok(_))) {
                actions.export_another = ui.button("Export another map…")
                    .on_hover_text("Return to the export settings and choose a destination for another HTML map.")
                    .clicked();
            } else {
                let picking = self.picker.is_some();
                let unavailable = if actions.options_changed {
                    Some("Wait for the updated estimate.")
                } else {
                    self.unavailable_reason()
                };
                actions.choose_file = ui
                    .add_enabled(!picking, egui::Button::new(if self.destination.is_some() { "Change file…" } else { "Choose file…" }))
                    .on_hover_text("Choose the filename and folder. The file picker asks before replacing an existing file.")
                    .on_disabled_hover_text("Finish or dismiss the open file picker.")
                    .clicked();
                actions.export = ui
                    .add_enabled(unavailable.is_none(), egui::Button::new("Export map"))
                    .on_hover_text("Prepare the included data and write the HTML map to the chosen file.")
                    .on_disabled_hover_text(unavailable.unwrap_or_default())
                    .clicked();
            }
            actions.close = ui.button("Close")
                .on_hover_text("Hide this window. Coverage preparation for the estimate stops. An export you already started continues. Reopen it with Interactive Map (HTML)… in the File → Export menu.")
                .clicked();
        });
    }

    fn unavailable_reason(&self) -> Option<&'static str> {
        if self.picker.is_some() {
            Some("Finish choosing the HTML file first.")
        } else if self.destination.is_none() {
            Some("Choose where to save the map first.")
        } else if self.include_google_preview
            && let Err(message) = self.google_credentials.validate()
        {
            Some(message)
        } else {
            match &self.preview {
                None => Some("Wait for the map estimate to finish."),
                Some(Err(_)) => Some("Resolve the preview error before exporting."),
                Some(Ok(preview)) if preview.site_count == 0 => {
                    Some("Choose a scope with at least one site whose Hidden flag is off.")
                }
                Some(Ok(preview)) if preview.coverage_limit.is_some() => {
                    Some("Adjust the coverage options to fit the single-file limit.")
                }
                Some(Ok(preview)) if preview.coverage_status == CoverageStatus::Mismatch => {
                    Some("Reopen this window to prepare coverage again.")
                }
                Some(Ok(_)) => None,
            }
        }
    }
}

fn show_site_list(ui: &mut egui::Ui, title: &str, names: &[String], help: &str, open: bool) {
    egui::CollapsingHeader::new(format!("{title} ({})", names.len()))
        .id_salt(title)
        .default_open(open)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(title)
                .max_height(90.0)
                .show_rows(
                    ui,
                    ui.text_style_height(&egui::TextStyle::Body),
                    names.len(),
                    |ui, rows| {
                        for name in &names[rows] {
                            ui.add(egui::Label::new(name).truncate())
                                .on_hover_text(name);
                        }
                    },
                );
        })
        .header_response
        .on_hover_text(help);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen_file() -> WebMapExportDialog {
        WebMapExportDialog {
            destination: Some(ApprovedDestination {
                document: ExportDocument {
                    epoch: 3,
                    network_path: Some(PathBuf::from("before.json")),
                },
                path: PathBuf::from("shared.html"),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn web_map_export_discards_a_destination_chosen_for_another_document() {
        for (epoch, name) in [(3, "saved-as.json"), (4, "before.json")] {
            let mut dialog = chosen_file();
            assert!(
                dialog
                    .take_approved_destination(epoch, Some(Path::new(name)))
                    .is_none()
            );
            assert!(dialog.destination.is_none());
            assert!(dialog.action_error.is_some());
        }
    }

    #[test]
    fn web_map_export_keeps_the_destination_when_options_change() {
        let mut dialog = chosen_file();
        dialog.options.scope = ExportScope::Selected;
        dialog.options.include_coverage = false;
        assert_eq!(
            dialog.take_approved_destination(3, Some(Path::new("before.json"))),
            Some(PathBuf::from("shared.html"))
        );
    }
}
