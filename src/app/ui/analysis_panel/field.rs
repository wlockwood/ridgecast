//! Read-only field workbench. No source paths or evidence enter project state.
use crate::analysis::{
    jobs::CancellationToken,
    observations::{
        ImportRequest, MAX_BYTES, SourceFormat, SourceMetadata, import_observations,
        matching::{LocalStudy, MatchedStudy, ModelSnapshot, Privacy},
        score::{FieldData, FieldReport},
        validation::{
            Holdout, ModelVariant, Pending, Question, ValidationReport, prepare_comparison,
            prepare_fit, recording_spent,
        },
    },
    route_input::{RouteOrigin, RouteSource, read_routes},
};
use crate::app::RidgeCastApp;
use crate::graph::{models::NodeId, routing::MeshNetwork};
use eframe::egui;
use std::{
    io::{Read, Write},
    sync::{Arc, mpsc},
};

#[derive(Clone, PartialEq)]
struct Stamp {
    noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    epoch: u64,
    authored: u64,
    topology: u64,
    frequency: u64,
    model: ModelSnapshot,
}

#[derive(Default, Clone)]
struct Recording {
    authorized: bool,
    hardware: String,
    clock: String,
    accuracy: String,
}

#[derive(Default)]
pub(super) struct Controls {
    pub(super) open: bool,
    recording: Recording,
    privacy: Privacy,
    study: Option<Arc<MatchedStudy>>,
    data: Option<FieldData>,
    report: Option<Arc<FieldReport>>,
    inspected: bool,
    validation: ValidationControls,
    inspection: super::reports::FieldInspection,
    station: usize,
    node: String,
    summary: String,
    status: String,
    stamp: Option<Stamp>,
    stale: bool,
    pending: Option<(CancellationToken, mpsc::Receiver<Result<Reply, String>>)>,
}

enum Action {
    Check,
    Score(FieldData),
    Validate(FieldData, NodeId, Question),
    SaveValidation(Arc<ValidationReport>),
    OpenValidation,
    Csv(Arc<FieldReport>),
    Center(f64, f64),
    Load(Recording, SourceFormat),
    Restore,
    Save,
    Export(Privacy),
    Bind(String, Option<NodeId>),
    Track(String),
}

enum Reply {
    Current(bool),
    Report(Pending<FieldReport>),
    Validation(Pending<ValidationReport>),
    Reviewed(Arc<MatchedStudy>, String, bool, bool),
    Saved,
}

fn read_file(extension: &str, cancel: &CancellationToken) -> Result<Vec<u8>, String> {
    let path = pollster::block_on(
        rfd::AsyncFileDialog::new()
            .add_filter("Local field data", &[extension])
            .pick_file(),
    )
    .ok_or("Selection canceled.")?;
    let mut file = std::fs::File::open(path.path()).map_err(|_| "Cannot open file.")?;
    let meta = file.metadata().map_err(|_| "Cannot inspect file.")?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
        return Err("Choose a regular file up to 8 MiB.".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let mut block = [0u8; 16384];
    loop {
        cancel.check().map_err(|e| e.to_string())?;
        let n = file.read(&mut block).map_err(|_| "Cannot read file.")?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > MAX_BYTES {
            return Err("File grew beyond 8 MiB.".into());
        }
        bytes.extend_from_slice(&block[..n]);
    }
    Ok(bytes)
}

fn save_file(name: &str, bytes: &[u8], cancel: &CancellationToken) -> Result<Reply, String> {
    let file = pollster::block_on(rfd::AsyncFileDialog::new().set_file_name(name).save_file())
        .ok_or("Selection canceled.")?;
    let temporary = crate::shared_config::stage_atomic_write(file.path(), |f| {
        for chunk in bytes.chunks(16384) {
            cancel.check().map_err(std::io::Error::other)?;
            f.write_all(chunk)?;
        }
        Ok(())
    })
    .map_err(|_| "Could not stage the local file.")?;
    cancel.check().map_err(|e| e.to_string())?;
    temporary
        .persist_noclobber(file.path())
        .map_err(|_| "Choose a new writable filename. Existing files are preserved.")?;
    Ok(Reply::Saved)
}

fn bound(value: &str) -> Result<Option<f64>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    value
        .trim()
        .parse()
        .map(Some)
        .map_err(|_| "Enter nonnegative clock and accuracy bounds or leave them empty.".into())
}

impl Recording {
    fn metadata(self) -> Result<SourceMetadata, String> {
        if !self.authorized {
            return Err("Confirm recording rights first.".into());
        }
        Ok(SourceMetadata {
            rights: Some("Operator confirmed permission for local analysis".into()),
            hardware: (!self.hardware.is_empty()).then_some(self.hardware),
            clock_error_ms: bound(&self.clock)?,
            position_accuracy_m: bound(&self.accuracy)?,
            ..Default::default()
        })
    }
}

fn run(
    action: Action,
    study: Option<Arc<MatchedStudy>>,
    mesh: MeshNetwork,
    model: ModelSnapshot,
    cancel: &CancellationToken,
) -> Result<Reply, String> {
    let loaded = matches!(action, Action::Load(..));
    let validation = match &action {
        Action::Validate(_, receiver, question) => Some((*receiver, *question)),
        _ => None,
    };
    let existing = || study.as_deref().ok_or("Load a recording first.");
    let next = match action {
        Action::Center(..) => return Err("Map action requires an open view.".into()),
        Action::SaveValidation(report) => {
            let bytes = report.encode(cancel).map_err(|e| e.to_string())?;
            return save_file("private-validation.jsonl", &bytes, cancel);
        }
        Action::OpenValidation => {
            let bytes = read_file("jsonl", cancel)?;
            return ValidationReport::prepare_reopen(&bytes, cancel)
                .map(Reply::Validation)
                .map_err(|e| e.to_string());
        }
        Action::Score(data) | Action::Validate(data, ..) => {
            let source = existing()?;
            if !source
                .inputs_current(&mesh, &model, cancel)
                .map_err(|e| e.to_string())?
            {
                return Err("Station or model inputs changed. Check the study again.".into());
            }
            let mut input = source
                .with_bindings(source.approved().clone())
                .map_err(|e| e.to_string())?;
            input.data = Some(data);
            if let Some((receiver, question)) = validation {
                let split = Holdout::freeze(&input, receiver, question, cancel)
                    .map_err(|e| e.to_string())?;
                return prepare_fit(&input, &split, &[ModelVariant::ReceiverMedian12Db], cancel)
                    .map(Reply::Validation)
                    .map_err(|e| e.to_string());
            }
            return prepare_comparison(&input, cancel)
                .map(Reply::Report)
                .map_err(|e| e.to_string());
        }
        Action::Csv(report) => {
            let csv = report.redacted_csv(cancel).map_err(|e| e.to_string())?;
            return save_file("field-report-experimental.csv", csv.as_bytes(), cancel);
        }
        Action::Check => {
            return existing()?
                .inputs_current(&mesh, &model, cancel)
                .map(Reply::Current)
                .map_err(|e| e.to_string());
        }
        Action::Load(form, format) => {
            let metadata = form.metadata()?;
            let bytes = read_file(
                if format == SourceFormat::CsvV1 {
                    "csv"
                } else {
                    "json"
                },
                cancel,
            )?;
            let preview = import_observations(
                &ImportRequest {
                    format,
                    metadata,
                    bytes: &bytes,
                },
                cancel,
            )
            .map_err(|e| e.to_string())?;
            MatchedStudy::new(Arc::new(preview.set), mesh, model, None, cancel)
        }
        Action::Restore => {
            let bytes = read_file("json", cancel)?;
            let saved = LocalStudy::decode(&bytes, cancel).map_err(|e| e.to_string())?;
            existing()?.restore(saved, cancel)
        }
        Action::Bind(station, id) => {
            let current = existing()?;
            let mut saved = current.approved().clone();
            saved.bindings.insert(station, id);
            current.with_bindings(saved)
        }
        Action::Track(receiver) => {
            let bytes = read_file("gpx", cancel)?;
            let xml = std::str::from_utf8(&bytes).map_err(|_| "Expected UTF-8 GPX.")?;
            let tracks =
                read_routes(&RouteSource::Gpx(xml), cancel).map_err(|_| "Invalid GPX track.")?;
            let mut tracks = tracks.iter().filter(|t| t.origin == RouteOrigin::Track);
            let (Some(track), None) = (tracks.next(), tracks.next()) else {
                return Err("Select GPX containing exactly one recorded track.".into());
            };
            let current = existing()?;
            current
                .with_bindings(current.approved().clone())
                .and_then(|s| s.with_track(&receiver, track, cancel))
        }
        Action::Save => {
            let bytes = serde_json::to_vec(existing()?.approved())
                .map_err(|_| "Cannot encode private study.")?;
            return save_file("private-study.json", &bytes, cancel);
        }
        Action::Export(privacy) => {
            let json = existing()?
                .station_export(privacy, cancel)
                .map_err(|e| e.to_string())?;
            return save_file("station-review-experimental.json", json.as_bytes(), cancel);
        }
    }
    .map_err(|e| e.to_string())?;
    let counts = next
        .summary()
        .into_iter()
        .map(|(reason, n)| format!("{reason} {n}"))
        .collect::<Vec<_>>()
        .join(" · ");
    let mut missing = 0;
    let mut unknown = 0;
    for (index, rx) in next.records.receptions.iter().enumerate() {
        cancel.check().map_err(|e| e.to_string())?;
        missing +=
            usize::from(rx.event.position.is_none() && !next.track_positions.contains_key(&index));
        unknown += usize::from(rx.sender.is_none());
    }
    let summary = format!(
        "{counts}\nReceptions {} · missing observer positions {missing} · unknown emitters {unknown} · GPX matches {} · attempts {} · listening windows {} · undirected pairs {}",
        next.records.receptions.len(),
        next.track_positions.len(),
        next.records.transmissions.len(),
        next.records.monitoring_windows.len(),
        next.records.undirected_pairs.len()
    );
    let inspected = recording_spent(&next.records).map_err(|e| e.to_string())?;
    Ok(Reply::Reviewed(Arc::new(next), summary, loaded, inspected))
}

impl Controls {
    fn cancel(&mut self) {
        if let Some((token, rx)) = self.pending.take() {
            token.cancel();
            match rx.try_recv() {
                Ok(Ok(Reply::Validation(report))) => report.discard(),
                Ok(Ok(Reply::Report(report))) => report.discard(),
                other => rayon::spawn(move || drop(other)),
            }
            rayon::spawn(move || drop(rx));
        }
    }
    fn clear(&mut self) {
        self.cancel();
        let previous = std::mem::take(self);
        rayon::spawn(move || drop(previous));
    }
    fn start(&mut self, action: Action, mesh: MeshNetwork, stamp: Stamp, ctx: egui::Context) {
        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        self.pending = Some((cancel.clone(), rx));
        self.stamp = Some(stamp.clone());
        self.status.clear();
        let current = self.study.clone();
        std::thread::spawn(move || {
            let result = run(action, current, mesh, stamp.model, &cancel);
            if !cancel.is_canceled() {
                let _ = tx.send(result);
                ctx.request_repaint();
            }
        });
    }

    // Cheap revisions are a hint. Compare the authored evidence on a worker
    // before invalidating a station decision or a joined GPX observation.
    fn poll(&mut self, current: &Stamp) -> bool {
        if let Some(old) = &self.stamp
            && old != current
        {
            if old.epoch == current.epoch && self.study.is_some() {
                self.cancel();
                self.stale = true;
                return true;
            }
            self.clear();
            self.open = true;
            self.status =
                "Network or model changed. Reload the recording for a fresh review.".into();
            return false;
        }
        let Some((_, rx)) = &self.pending else {
            return false;
        };
        let answer = match rx.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => Err("Review worker stopped.".into()),
        };
        self.pending = None;
        match answer {
            Err(e) => self.status = e,
            Ok(Reply::Current(current)) => self.stale = !current,
            Ok(Reply::Validation(pending)) => {
                let Some(report) = pending.accept(self.data.as_ref().map(FieldData::version))
                else {
                    self.status = "Validation canceled or cache changed. Retry validation.".into();
                    return false;
                };
                self.inspected |= report.summary.fit.inspected()
                    && self
                        .study
                        .as_ref()
                        .is_some_and(|s| s.records.manifest.sha256 == report.summary.source_sha256);
                self.validation.replace(Some(Arc::new(report)));
            }
            Ok(Reply::Report(pending)) => {
                let Some(report) = pending.accept(self.data.as_ref().map(FieldData::version))
                else {
                    self.status = "Comparison canceled or cache changed. Compare again.".into();
                    return false;
                };
                self.inspected |= !report.groups.is_empty();
                self.inspection = Default::default();
                if let Some(old) = self.report.replace(Arc::new(report)) {
                    rayon::spawn(move || drop(old));
                }
            }
            Ok(Reply::Saved) => self.status = "Saved a new local file.".into(),
            Ok(Reply::Reviewed(next, summary, loaded, inspected)) => {
                self.validation.replace(None);
                self.inspected = inspected;
                if let Some(previous) = self.report.take() {
                    rayon::spawn(move || drop(previous));
                }
                self.summary = summary;
                if loaded {
                    self.station = 0;
                    self.node.clear();
                    self.privacy = Privacy::default();
                    self.recording = Recording::default();
                    self.stale = false;
                }
                if let Some(previous) = self.study.replace(next) {
                    rayon::spawn(move || drop(previous));
                }
            }
        }
        false
    }
}

fn action_button(ui: &mut egui::Ui, enabled: bool, label: &str, help: &str) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(label))
        .on_hover_text(help)
        .on_disabled_hover_text(help)
}

fn compare_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    action_button(
        ui,
        enabled,
        "Compare predictions",
        "Inspecting all residuals spends this recording for validation. Use cached terrain for up to 4096 paths. Receiver position uncertainty must be within 50 m and clock uncertainty within 1000 ms. Link delivery requires confirmed sends and continuous logging.",
    )
}

#[derive(Default)]
struct ValidationControls {
    question: Question,
    fresh: bool,
    preview: bool,
    selected: usize,
    report: Option<Arc<ValidationReport>>,
}

fn validation_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    action_button(
        ui,
        enabled,
        "Test receiver offset",
        "Choose a matched receiver, reserve fresh evidence and select the question first. Fit one offset within ±12 dB from training groups. This spends the evaluation even if the result is negative.",
    )
}

impl ValidationControls {
    fn replace(&mut self, report: Option<Arc<ValidationReport>>) {
        let previous = std::mem::replace(
            self,
            Self {
                report,
                ..Default::default()
            },
        );
        rayon::spawn(move || drop(previous));
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        receiver: Option<NodeId>,
        data: Option<&FieldData>,
        source: Option<[u8; 32]>,
        inspected: bool,
    ) -> Option<Action> {
        let mut action = None;
        if ui.button("Open private validation…")
            .on_hover_text("Read a historical v1 JSON Lines report. This also marks its source as spent for this session.")
            .clicked() {
            action = Some(Action::OpenValidation);
        }
        let spent = inspected
            || self.report.as_ref().is_some_and(|r| {
                Some(r.summary.source_sha256) == source && r.summary.fit.inspected()
            });
        if source.is_some() && !spent {
            ui.collapsing("Reserve observations before comparing", |ui| {
                ui.label(receiver.map_or_else(|| "Select a confirmed receiver below.".into(),
                    |id| format!("Receiver #{id} · one training offset, limited to ±12 dB")));
                ui.horizontal_wrapped(|ui| {
                    for (question,label,help) in [
                        (Question::Pairs,"Unseen links","Keep both directions of each pair together."),
                        (Question::Sites,"Unseen peer sites","Withhold every radio at a peer site. Ungrouped radios count separately."),
                        (Question::LaterDays,"Later UTC days","Reserve the last fifth of dated UTC days. Exclude uncertain day boundaries."),
                    ] {
                        if ui.radio_value(&mut self.question,question,label).on_hover_text(help).changed() { self.fresh = false; }
                    }
                });
                ui.checkbox(&mut self.fresh,"This recording was never inspected or used for tuning")
                    .on_hover_text("A changed hypothesis requires independent observations. Copies and previous sessions may be undetectable.");
                if validation_button(ui, self.fresh && receiver.is_some() && data.is_some()).clicked()
                    && let (Some(id), Some(data)) = (receiver,data) {
                    action = Some(Action::Validate(data.clone(),id,self.question));
                    self.fresh = false;
                }
            }).header_response.on_hover_text("Decide which observations to withhold before looking at errors.");
        } else if spent {
            ui.label("Recording spent. Use fresh observations for a different hypothesis.");
        }
        let Some(report) = &self.report else {
            return action;
        };
        let summary = &report.summary;
        let fit = &summary.fit;
        let historical = report.historical() || report.data != data.map(FieldData::version);
        if historical {
            self.preview = false;
            ui.label("Historical validation · read only");
        }
        ui.strong(format!("Receiver #{} · {:?} · training {} rows / {} groups · withheld {} rows / {} groups · {} excluded",
            summary.receiver, summary.question, fit.training_rows,fit.training_groups,fit.withheld_rows,fit.withheld_groups,fit.excluded));
        ui.label(format!(
            "Baseline {} · training group median, limited to ±12 dB",
            summary.model.label()
        ));
        ui.label(format!(
            "Validation source SHA-256 {}",
            fingerprint(summary.source_sha256)
        ));
        ui.label(format!(
            "Split SHA-256 {}",
            fingerprint(summary.split_sha256)
        ));
        if let (Some(offset), Some(e)) = (fit.offset_db, fit.errors) {
            ui.label(format!("Offset {offset:+.2} dB · withheld mean absolute error {:.2} → {:.2} dB\nGain {:+.2} dB · group standard error {:.2} dB · worst group {:+.2} dB",
                e.baseline_mae_db,e.candidate_mae_db,e.gain_db,e.cluster_standard_error_db,e.worst_group_gain_db));
            if !fit.improved() {
                ui.label("Rejected. At least one withheld group did not improve.");
            } else if !historical {
                ui.checkbox(&mut self.preview, "Use reviewed offset in this scenario preview")
                    .on_hover_text("Applies only to eligible rows of this receiver here. Clear to undo. Project settings and comparison CSV stay unchanged.");
            }
        } else {
            ui.label("Insufficient evidence. Need at least four eligible training groups and two withheld groups.");
        }
        if !report.rows.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label("Reception");
                let mut number = self.selected + 1;
                ui.add(egui::DragValue::new(&mut number).range(1..=report.rows.len()))
                    .on_hover_text("Inspect a reception in source order, including exclusions.");
                self.selected = number.saturating_sub(1);
                match report.rows.get(self.selected) {
                    Some(Ok(p)) => {
                        let Some(level) = report.preview_dbm(self.selected, self.preview) else { return; };
                        ui.label(format!("#{} → #{} · {:?} · {:.6} MHz · observed {:.2} dBm · preview {level:.2} dBm",
                            p.endpoints[0],p.endpoints[1],p.fold,p.frequency_mhz,p.measured_dbm));
                    }
                    Some(Err(reason)) => {ui.label(format!("Excluded · {reason:?}"));}
                    None => {}
                }
            });
        }
        if ui.button("Save private validation…")
            .on_hover_text("New v1 JSON Lines file with numeric IDs, source and split fingerprints, dates, measurements and predictions. Keep private.")
            .clicked() {
            action = Some(Action::SaveValidation(report.clone()));
        }
        action
    }
}

fn binding_help(enabled: bool) -> &'static str {
    if enabled {
        "Confirm this radio by stable ID in the study only. Check any conflicting external ID first."
    } else {
        "Disabled radios and markers cannot be matched. Choose an enabled radio."
    }
}

fn fingerprint(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut checksum = String::new();
    for byte in bytes {
        let _ = write!(&mut checksum, "{byte:02x}");
    }
    checksum
}

fn radio_label(mesh: &MeshNetwork, id: NodeId) -> Option<String> {
    let node = mesh.get_node(id)?;
    let hardware = node
        .attributes
        .get("hardware")
        .or(node.equipment_configuration_id.as_ref())
        .map_or("unknown", String::as_str);
    Some(format!(
        "#{id} {} · hardware {hardware}",
        node.active_name()
    ))
}

impl Controls {
    fn panel(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        ui.label(
            "Local review only. No node or antenna edits. Closing clears the in-memory study.",
        );
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        if self.pending.is_some() {
            if self.stale {
                ui.label("Checking station and model settings. Your previous review is retained.");
            }
            ui.spinner();
            if ui.button("Cancel").on_hover_text("Discard this operation and retain the previous review. Close any open file picker.").clicked(){
                self.cancel();
                self.status="Canceled.".into();
            }
            return None;
        }
        ui.collapsing("Recording details for the next import",|ui|{
            for (label,text,help) in [
                ("Hardware",&mut self.recording.hardware,"Recording hardware. Leave empty if unknown."),
                ("Clock error (ms)",&mut self.recording.clock,"Maximum timing uncertainty, including GPX alignment. Blank means unknown."),
                ("Position error (m)",&mut self.recording.accuracy,"Maximum position uncertainty including any movement during the clock error. Blank means unknown."),
            ]{
                ui.horizontal(|ui|{
                    ui.label(label);
                    ui.add(egui::TextEdit::singleline(text).char_limit(256)).on_hover_text(help);
                });
            }
        }).header_response.on_hover_text("Set optional hardware and uncertainty bounds before loading.");
        ui.checkbox(&mut self.recording.authorized,"I have permission to analyze this recording locally").on_hover_text("Confirm permission from the owner before loading personal data. Sharing may require additional permission.");
        ui.horizontal_wrapped(|ui|{
            for (format,label) in [(SourceFormat::CsvV1,"Field CSV…"),(SourceFormat::WaevV1,"Waev JSON…")]{
                if action_button(ui,self.recording.authorized,label,"Confirm permission, then choose a new recording up to 8 MiB. A successful import replaces this review.").clicked(){
                    action=Some(Action::Load(self.recording.clone(),format));
                }
            }
        });
        let Some(study) = &self.study else {
            return self.validation.show(ui, None, None, None, false).or(action);
        };
        if self.stale {
            ui.label("This review is unavailable until station and model inputs match. Undo changes, check again or reload the recording.");
            if ui.button("Check again").on_hover_text("Compare current settings with the retained review without changing your choices.").clicked(){
                action=Some(Action::Check);
            }
            return action;
        }
        ui.separator();
        let manifest = &study.records.manifest;
        let meta = &manifest.metadata;
        let checksum = fingerprint(manifest.sha256);
        ui.label(format!("Loaded {:?} · SHA-256 {checksum}", manifest.format));
        let bound_label =
            |value: Option<f64>| value.map_or_else(|| "unknown".into(), |v| v.to_string());
        ui.label(format!(
            "Hardware {} · clock error {} ms · position error {} m",
            meta.hardware.as_deref().unwrap_or("unknown"),
            bound_label(meta.clock_error_ms),
            bound_label(meta.position_accuracy_m)
        ));
        ui.label(&self.summary);
        let receiver = study
            .review
            .stations
            .keys()
            .nth(self.station)
            .and_then(|id| study.node_id(id));
        let inspected = self.inspected;
        if let Some(next) = self.validation.show(
            ui,
            receiver,
            self.data.as_ref(),
            Some(manifest.sha256),
            inspected,
        ) {
            action = Some(next);
        }
        if !inspected {
            ui.weak("Comparing all errors spends the recording for validation.");
        }
        if compare_button(
            ui,
            self.data.is_some()
                && (!study.records.receptions.is_empty()
                    || !study.records.transmissions.is_empty()),
        )
        .clicked()
        {
            action = self.data.clone().map(Action::Score);
        }
        if let Some(report) = &self.report {
            if report.data != self.data.as_ref().map(FieldData::version) {
                ui.label("Historical comparison. Cached inputs changed. Compare again to refresh.");
            }
            if let Some((lat, lon)) = self.inspection.show(ui, report) {
                action = Some(Action::Center(lat, lon));
            }
            if ui.button("Export redacted CSV…").on_hover_text("Save v1 outcomes, radio measurements, predictions and errors. No locations, names, times or identifiers. Values and order may still identify someone. Check sharing rights.").clicked(){
                action=Some(Action::Csv(report.clone()));
            }
        }
        ui.horizontal_wrapped(|ui|{
            if ui.button("Save private bindings…").on_hover_text("Save station IDs, explicit choices and source/network digests to a new private local file. Keep it out of shared folders.").clicked(){action=Some(Action::Save);}
            if ui.button("Restore bindings…").on_hover_text("Replace current decisions with a private study for this exact recording and network.").clicked(){action=Some(Action::Restore);}
        });
        let count = study.review.stations.len();
        if count == 0 {
            return action;
        }
        let previous = self.station;
        ui.horizontal_wrapped(|ui| {
            if action_button(
                ui,
                self.station > 0,
                "Previous",
                "Review the previous station.",
            )
            .clicked()
            {
                self.station -= 1;
            }
            ui.label(format!("Station {} / {count}", self.station + 1));
            if action_button(
                ui,
                self.station + 1 < count,
                "Next",
                "Review the next station.",
            )
            .clicked()
            {
                self.station += 1;
            }
        });
        if previous != self.station {
            self.validation.fresh = false;
            self.node.clear();
        }
        let Some((station, row)) = study.review.stations.iter().nth(self.station) else {
            return action;
        };
        let reason = if study.approved().bindings.contains_key(station) {
            "reviewer decision"
        } else {
            row.reason
        };
        ui.strong(format!(
            "{station} · {:?} · {reason}",
            study.approved().state(station, row)
        ));
        if let Some(label) = study
            .node_id(station)
            .and_then(|id| radio_label(&study.network, id))
        {
            ui.label(label);
        }
        for candidate in &row.candidates {
            let distance = candidate
                .distance_m
                .map_or_else(|| "distance unknown".into(), |m| format!("{m:.1} m"));
            if let Some(label) = radio_label(&study.network, candidate.id) {
                let enabled = study.network.get_node(candidate.id).is_some_and(|n| {
                    n.enabled && n.node_type != crate::graph::models::NodeType::Marker
                });
                if action_button(
                    ui,
                    enabled,
                    &format!("Confirm {label} · {distance} · {}", candidate.evidence),
                    binding_help(enabled),
                )
                .clicked()
                {
                    action = Some(Action::Bind(station.clone(), Some(candidate.id)));
                }
            }
        }
        ui.horizontal_wrapped(|ui|{
            ui.add(egui::TextEdit::singleline(&mut self.node).desired_width(95.).char_limit(10).hint_text("Node ID")).on_hover_text("Enter an existing stable numeric node ID for manual review.");
            let id=self.node.parse::<NodeId>().ok();
            if let Some(id)=id && let Some(label)=radio_label(&study.network,id){
                let enabled=study.network.get_node(id).is_some_and(|n|n.enabled && n.node_type!=crate::graph::models::NodeType::Marker);
                if action_button(ui,enabled,&format!("Confirm {label}"),binding_help(enabled)).clicked(){action=Some(Action::Bind(station.clone(),Some(id)));}
                if !enabled {ui.weak(binding_help(false));}
            }else if !self.node.is_empty(){ui.label("Unknown node");}
            if ui.button("Exclude").on_hover_text("Leave this station out of analysis. Confirm a radio later to include it.").clicked(){action=Some(Action::Bind(station.clone(),None));}
            if action_button(ui,meta.clock_error_ms.is_some() && meta.position_accuracy_m.is_some(),"Join GPX…","Declare both uncertainty bounds before import. Choose an authorized GPX track for this receiver. Replaces any previous track and fills only missing positions at unique exact times.").clicked(){
                action=Some(Action::Track(station.clone()));
            }
        });
        ui.separator();
        ui.heading("Station export preview");
        ui.horizontal_wrapped(|ui|{
            ui.checkbox(&mut self.privacy.pseudonymize,"Pseudonymize").on_hover_text("Replace recording identifiers with numbered labels. Patterns may still identify a station.");
            ui.checkbox(&mut self.privacy.omit_coordinates,"Omit coordinates").on_hover_text("Exclude all latitude and longitude values from the station summary.");
        });
        let identity = if self.privacy.pseudonymize {
            "station number"
        } else {
            "original station ID"
        };
        let coordinates = if self.privacy.omit_coordinates {
            ""
        } else {
            " · WGS84 latitude/longitude (degrees) when unique"
        };
        ui.label(format!(
            "JSON v1 · all {count} stations · {identity} · match status{coordinates}"
        ));
        ui.label("No track, event details, node IDs or hardware. Check sharing permission before exporting.");
        if ui
            .button("Export station summary…")
            .on_hover_text("Write only the previewed fields to a new JSON file.")
            .clicked()
        {
            action = Some(Action::Export(self.privacy));
        }
        action
    }
}

impl RidgeCastApp {
    pub(crate) fn open_field_evidence(&mut self) {
        self.analysis.field.open = true;
    }
    pub(crate) fn clear_field_evidence(&mut self) {
        self.analysis.field.clear();
    }
    pub(super) fn show_field_evidence(&mut self, ui: &mut egui::Ui) {
        if !self.analysis.field.open {
            return;
        }
        self.analysis.field.data = Some(FieldData {
            terrain: self.terrain_manager.clone(),
            land: self.land_cover_manager.clone(),
            population: self.population_manager.clone(),
        });
        let stamp = Stamp {
            noise: self.mesh.config.ambient_noise.clone(),
            epoch: self.network_document.epoch,
            authored: self.network_document.authored_revision(),
            topology: self.mesh.topology_revision(),
            frequency: self.mesh.frequency_mhz.to_bits(),
            model: ModelSnapshot {
                propagation: self.radio_settings.propagation_settings.clone(),
                land_cover: self.land_cover_config.clone(),
            },
        };
        if self.analysis.field.poll(&stamp) {
            self.analysis.field.start(
                Action::Check,
                self.mesh.analysis_source_snapshot(),
                stamp.clone(),
                ui.ctx().clone(),
            );
        }
        let mut open = true;
        let mut action = None;
        let ctx = ui.ctx().clone();
        crate::app::ui::window_layout::fit_to_contents(
            egui::Window::new("Field Evidence (experimental)")
                .open(&mut open)
                .default_width(620.),
            &ctx,
        )
        .show(&ctx, |ui| {
            crate::app::ui::window_layout::scrolling_body(ui, |ui| {
                action = self.analysis.field.panel(ui)
            });
        });
        if !open {
            self.clear_field_evidence();
        } else if let Some(Action::Center(lat, lon)) = action {
            self.map_manager
                .memory
                .center_at(walkers::Position::new(lon, lat));
        } else if let Some(action) = action {
            self.analysis
                .field
                .start(action, self.mesh.analysis_source_snapshot(), stamp, ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn stamp() -> Stamp {
        Stamp {
            noise: Default::default(),
            epoch: 1,
            authored: 1,
            topology: 0,
            frequency: 0,
            model: Default::default(),
        }
    }

    fn imported(metadata: SourceMetadata, network: MeshNetwork) -> MatchedStudy {
        let cancel = CancellationToken::new();
        let mut request=ImportRequest::csv(b"event,event_id,sender,receiver,time,metadata\nreception,r,alpha,beta,2026-01-01T00:00:00Z,synthetic-recording-only");
        request.metadata = metadata;
        let set = import_observations(&request, &cancel).unwrap().set;
        MatchedStudy::new(Arc::new(set), network, Default::default(), None, &cancel).unwrap()
    }

    #[test]
    fn field_review_next_recording_needs_fresh_declarations() {
        let mut controls = Controls {
            recording: Recording {
                authorized: true,
                hardware: "synthetic receiver".into(),
                clock: "30".into(),
                accuracy: "7".into(),
            },
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        controls.pending = Some((CancellationToken::new(), rx));
        let first = imported(
            SourceMetadata {
                position_accuracy_m: Some(7.),
                clock_error_ms: Some(30.),
                hardware: Some("synthetic receiver".into()),
                ..Default::default()
            },
            MeshNetwork::new(),
        );
        tx.send(Ok(Reply::Reviewed(
            Arc::new(first),
            String::new(),
            true,
            false,
        )))
        .unwrap();
        controls.poll(&stamp());
        assert!(!controls.recording.authorized);
        assert!(controls.recording.hardware.is_empty());
        assert!(controls.recording.clock.is_empty() && controls.recording.accuracy.is_empty());
        controls.recording.authorized = true;
        let metadata = controls.recording.metadata().unwrap();
        assert_eq!(metadata.hardware, None);
        assert_eq!(metadata.position_accuracy_m, None);
        assert_eq!(metadata.clock_error_ms, None);
        let cancel = CancellationToken::new();
        let mut second = ImportRequest::csv(
            b"event,event_id,sender,receiver,time\nreception,s,alpha,beta,2026-01-01T00:00:00Z",
        );
        second.metadata = metadata;
        let next = MatchedStudy::new(
            Arc::new(import_observations(&second, &cancel).unwrap().set),
            MeshNetwork::new(),
            Default::default(),
            None,
            &cancel,
        )
        .unwrap();
        let track = synthetic_track();
        assert!(next.with_track("beta", &track, &cancel).is_err());
    }

    fn synthetic_track() -> crate::analysis::route_input::StudyRoute {
        read_routes(&RouteSource::Gpx(r#"<gpx><trk><trkseg><trkpt lat="1" lon="2"><time>2026-01-01T00:00:00Z</time></trkpt></trkseg></trk></gpx>"#),&CancellationToken::new()).unwrap().remove(0)
    }

    #[test]
    fn field_review_rechecks_authoring_without_losing_manual_match_or_track() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        let mut mesh = MeshNetwork::new();
        let mut node = NodeProfile {
            id: 40,
            ..Default::default()
        };
        mesh.add_node(node.clone());
        mesh.add_node(NodeProfile {
            id: 90,
            ..Default::default()
        });
        let study = imported(
            SourceMetadata {
                position_accuracy_m: Some(7.),
                clock_error_ms: Some(30.),
                ..Default::default()
            },
            mesh.analysis_source_snapshot(),
        );
        let mut approved = study.approved().clone();
        approved.bindings.insert("beta".into(), Some(40));
        let study = Arc::new(
            study
                .with_bindings(approved)
                .unwrap()
                .with_track("beta", &synthetic_track(), &CancellationToken::new())
                .unwrap(),
        );
        let mut current = stamp();
        current.topology = mesh.topology_revision();
        let mut controls = Controls {
            study: Some(study.clone()),
            stamp: Some(current.clone()),
            ..Default::default()
        };
        let mut recheck = |mesh: &MeshNetwork, stale: bool| {
            current.topology = mesh.topology_revision();
            assert!(controls.poll(&current));
            assert!(Arc::ptr_eq(controls.study.as_ref().unwrap(), &study));
            controls.stamp = Some(current.clone());
            let (tx, rx) = mpsc::channel();
            let token = CancellationToken::new();
            tx.send(run(
                Action::Check,
                controls.study.clone(),
                mesh.analysis_source_snapshot(),
                current.model.clone(),
                &token,
            ))
            .unwrap();
            controls.pending = Some((token, rx));
            assert!(!controls.poll(&current));
            assert_eq!(controls.stale, stale);
            let retained = controls.study.as_ref().unwrap();
            assert_eq!(retained.node_id("beta"), Some(40));
            assert_eq!(retained.receiver_position(0, 7., 30.), Some((1., 2.)));
        };
        mesh.add_link(DirectedLink {
            source_id: 40,
            target_id: 90,
            path_loss_db: 50.,
            snr_db: 4.,
            rsl_dbm: -60.,
            receiver_noise: None,
            provenance: Default::default(),
        });
        recheck(&mesh, false);
        mesh.clear_links();
        recheck(&mesh, false);
        node.hidden = true;
        node.range_circles = Some(Default::default());
        mesh.add_node(node.clone());
        recheck(&mesh, false);
        mesh.add_node(NodeProfile {
            tx_power_dbm: Some(10.),
            ..node.clone()
        });
        recheck(&mesh, true);
        mesh.add_node(node);
        recheck(&mesh, false);
    }

    #[test]
    fn field_review_panel_manual_eligibility_and_preview() {
        use crate::graph::models::{NodeProfile, NodeType};
        let mut network = MeshNetwork::new();
        network.add_node(NodeProfile {
            id: 40,
            name: "Off".into(),
            enabled: false,
            ..Default::default()
        });
        network.add_node(NodeProfile {
            id: 41,
            name: "Marker".into(),
            node_type: NodeType::Marker,
            ..Default::default()
        });
        network.add_node(NodeProfile {
            id: 42,
            name: "Ready".into(),
            ..Default::default()
        });
        let mut controls = Controls {
            study: Some(Arc::new(imported(Default::default(), network))),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        ctx.all_styles_mut(|s| {
            s.animation_time = 0.;
            s.interaction.tooltip_delay = 0.;
            s.interaction.tooltip_grace_time = 0.;
        });
        let mut frame = |node: &str, events| {
            controls.node = node.to_owned();
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200., 1000.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| action = controls.panel(ui),
            );
            let labels = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        t.visual_bounding_rect().center(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (action, labels)
        };
        let mut click = |node: &str, label: &str| {
            frame(node, vec![egui::Event::PointerGone]);
            let labels = frame(node, vec![]).1;
            let pos = labels
                .iter()
                .find(|(text, _)| text.contains(label))
                .unwrap_or_else(|| panic!("missing control {label}: {labels:?}"))
                .1;
            frame(node, vec![egui::Event::PointerMoved(pos)]);
            frame(node, vec![]);
            frame(node, vec![]);
            let help = frame(node, vec![]).1;
            let mouse = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(node, vec![mouse(true)]);
            let (action, labels) = frame(node, vec![mouse(false)]);
            (action, labels, help)
        };
        for node in ["40", "41"] {
            let (action, _, help) = click(node, &format!("Confirm #{node}"));
            assert!(action.is_none());
            assert!(
                help.iter()
                    .any(|(text, _)| text.contains("Disabled radios and markers")),
                "{help:?}"
            );
        }
        let (action, labels, _) = click("42", "Confirm #42");
        assert!(matches!(action, Some(Action::Bind(_, Some(42)))));
        assert!(
            labels
                .iter()
                .any(|(s, _)| s.contains("station number") && !s.contains("WGS84"))
        );
        let (_, labels, _) = click("42", "Pseudonymize");
        assert!(
            labels
                .iter()
                .any(|(s, _)| s.contains("original station ID") && !s.contains("WGS84"))
        );
        let (_, labels, _) = click("42", "Omit coordinates");
        assert!(
            labels
                .iter()
                .any(|(s, _)| s.contains("original station ID") && s.contains("WGS84"))
        );
        assert!(matches!(
            click("42", "Export station summary").0,
            Some(Action::Export(Privacy {
                pseudonymize: false,
                omit_coordinates: false
            }))
        ));
    }

    #[test]
    fn field_review_high_dpi_disabled_help_mouse_and_keyboard() {
        test_control(compare_button, "uncertainty");
    }

    #[test]
    fn field_review_holdout_accept_cancel_preview_undo_reopen_and_rebind() {
        use crate::engine::{
            landcover::LandCoverManager,
            population::PopulationManager,
            terrain::{TerrainManager, TerrainManagerConfig},
        };
        use crate::graph::models::NodeProfile;
        // Desktop DSM fixtures change the process-wide surface revision included
        // in FieldData::version, which would make this report historical mid-click.
        let _surface_guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("terrain/3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tiff =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        tiff.new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.; 4])
            .unwrap();
        drop(tiff);
        let data = FieldData {
            terrain: TerrainManager::with_config_prepared(
                Some(scratch.path().join("terrain")),
                TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: true,
                    enable_glo30: false,
                    enable_legacy_skadi_fallback: false,
                    downloads_offline: true,
                    ..Default::default()
                },
            )
            .into(),
            population: PopulationManager::with_sources(Some(scratch.path().join("pop")), vec![])
                .into(),
            land: LandCoverManager::new(Some(scratch.path().join("land"))).into(),
        };
        let mut current = stamp();
        current.model.land_cover.enabled = false;
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.;
        let mut csv =
            String::from("event,event_id,sender,receiver,rssi_dbm,frequency_mhz,lat_deg,lon_deg\n");
        for id in 1..=7 {
            let mut radio = NodeProfile {
                id,
                lat: 43.5,
                lon: -78.5,
                ..Default::default()
            };
            radio
                .attributes
                .insert("field_id".into(), format!("fixture{id}"));
            mesh.add_node(radio);
            if id != 7 {
                csv += &format!("reception,r{id},fixture{id},fixture7,-74,915,43.5,-78.45\n");
            }
        }
        let mut request = ImportRequest::csv(csv.as_bytes());
        request.metadata.clock_error_ms = Some(1.);
        request.metadata.position_accuracy_m = Some(5.);
        let token = CancellationToken::new();
        let records = Arc::new(import_observations(&request, &token).unwrap().set);
        let mut study = MatchedStudy::new(
            records.clone(),
            mesh.clone(),
            current.model.clone(),
            None,
            &token,
        )
        .unwrap();
        study.data = Some(data.clone());
        drop(prepare_comparison(&study, &token).unwrap());
        let study = Arc::new(study);
        let mut controls = Controls {
            study: Some(study.clone()),
            data: Some(data.clone()),
            stamp: Some(current.clone()),
            ..Default::default()
        };
        let queue = |controls: &mut Controls, reply, token| {
            let (tx, rx) = mpsc::channel();
            controls.pending = Some((token, rx));
            tx.send(Ok(reply)).unwrap();
        };
        let compute = |action, token: &CancellationToken| {
            run(
                action,
                Some(study.clone()),
                mesh.clone(),
                current.model.clone(),
                token,
            )
            .unwrap()
        };
        let validate = || Action::Validate(data.clone(), 7, Question::Pairs);
        for action in [validate(), Action::Score(data.clone())] {
            let stop = CancellationToken::new();
            queue(&mut controls, compute(action, &stop), stop);
            controls.cancel();
            assert!(!recording_spent(&records).unwrap());
        }
        queue(&mut controls, compute(validate(), &token), token.clone());
        assert!(!recording_spent(&records).unwrap());
        controls.poll(&current);
        assert!(recording_spent(&records).unwrap() && controls.inspected);
        let report = controls.validation.report.clone().unwrap();
        assert!(report.summary.fit.improved());
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        let frame = |controls: &mut Controls, events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1300., 1800.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let _ = controls.panel(ui);
                },
            )
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect().center(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
        };
        for enabled in [true, false] {
            let labels = frame(&mut controls, vec![]);
            let pos = labels
                .iter()
                .find(|(s, _)| s.contains("Use reviewed offset"))
                .unwrap()
                .1;
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&mut controls, vec![egui::Event::PointerMoved(pos)]);
            frame(&mut controls, vec![button(true)]);
            frame(&mut controls, vec![button(false)]);
            let level = report.preview_dbm(0, enabled).unwrap();
            assert_eq!(
                report.data,
                Some(data.version()),
                "the accepted report must remain current during preview interaction"
            );
            assert_eq!(controls.validation.preview, enabled);
            assert!(
                frame(&mut controls, vec![])
                    .iter()
                    .any(|(s, _)| s.contains(&format!("preview {level:.2} dBm")))
            );
        }
        let bytes = report.encode(&token).unwrap();
        queue(
            &mut controls,
            Reply::Validation(ValidationReport::prepare_reopen(&bytes, &token).unwrap()),
            token.clone(),
        );
        controls.poll(&current);
        let labels = frame(&mut controls, vec![]);
        assert!(
            labels
                .iter()
                .any(|(s, _)| s.contains("Historical validation"))
        );
        assert!(
            !labels
                .iter()
                .any(|(s, _)| s.contains("Use reviewed offset"))
        );
        queue(
            &mut controls,
            compute(Action::Bind("fixture7".into(), Some(7)), &token),
            token.clone(),
        );
        controls.poll(&current);
        assert!(controls.inspected && controls.validation.report.is_none());
        assert!(
            frame(&mut controls, vec![])
                .iter()
                .any(|(s, _)| s.contains("Recording spent"))
        );
    }

    #[test]
    fn field_review_holdout_high_dpi_disabled_help_mouse_and_keyboard() {
        test_control(validation_button, "fresh evidence");
    }

    fn test_control(button: fn(&mut egui::Ui, bool) -> egui::Response, tooltip: &str) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        ctx.all_styles_mut(|s| {
            s.animation_time = 0.;
            s.interaction.tooltip_delay = 0.;
            s.interaction.tooltip_grace_time = 0.;
        });
        let frame = |enabled, events| {
            let mut response = None;
            let out = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    response = Some(button(ui, enabled));
                },
            );
            (response.unwrap(), out)
        };
        let (disabled, _) = frame(false, vec![]);
        assert_eq!(ctx.pixels_per_point(), 2.);
        assert!(!disabled.enabled());
        let pos = disabled.rect.center();
        frame(false, vec![egui::Event::PointerMoved(pos)]);
        frame(false, vec![]);
        let (_, help) = frame(false, vec![]);
        assert!(
            help.shapes.iter().any(
                |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains(tooltip))
            )
        );
        let mouse = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(false, vec![mouse(true)]);
        assert!(!frame(false, vec![mouse(false)]).0.clicked());
        frame(true, vec![]);
        frame(true, vec![mouse(true)]);
        let (clicked, _) = frame(true, vec![mouse(false)]);
        assert!(clicked.clicked());
        clicked.request_focus();
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(frame(true, vec![enter]).0.clicked());
    }

    #[test]
    fn field_review_report_displays_unknown_and_discards_superseded_results() {
        let study = Arc::new(imported(Default::default(), MeshNetwork::new()));
        let report = prepare_comparison(&study, &CancellationToken::new()).unwrap();
        let mut controls = Controls {
            study: Some(study),
            stamp: Some(stamp()),
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Reply::Report(report))).unwrap();
        controls.pending = Some((CancellationToken::new(), rx));
        assert!(!controls.poll(&stamp()));
        let report = controls.report.clone().unwrap();
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        let out = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200., 1500.),
                )),
                ..Default::default()
            },
            |ui| {
                assert!(controls.panel(ui).is_none());
            },
        );
        let contains = |text: &str| {
            out.shapes
                .iter()
                .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains(text)))
        };
        assert!(contains("Link delivery within 2 s · unavailable"));
        assert!(contains("Unmatched or excluded endpoints"));
        assert!(contains("Export redacted CSV"));
        let (tx, rx) = mpsc::channel();
        let token = CancellationToken::new();
        tx.send(Ok(Reply::Report(
            prepare_comparison(controls.study.as_ref().unwrap(), &token).unwrap(),
        )))
        .unwrap();
        controls.pending = Some((token.clone(), rx));
        let mut edited = stamp();
        edited.noise.shared_band_occupancy_enabled = !edited.noise.shared_band_occupancy_enabled;
        assert!(controls.poll(&edited));
        assert!(token.is_canceled());
        assert!(Arc::ptr_eq(controls.report.as_ref().unwrap(), &report));
    }

    #[test]
    fn field_review_locate_and_redacted_csv_use_the_inspected_result() {
        use crate::analysis::observations::score::{Prediction, score_observations};
        let study = Arc::new(imported(Default::default(), MeshNetwork::new()));
        let mut report = score_observations(&study, &CancellationToken::new()).unwrap();
        let row = &mut report.rows[0];
        row.measurement.frequency_mhz = Some(915.0012);
        row.endpoints = Some([1, 2]);
        row.prediction = Ok(Arc::new(Prediction {
            positions: [(1., 2.), (3., 4.)],
            frequency_mhz: 915.001,
            bandwidth_hz: 125000.,
            distance_m: 100.,
            terrain: "clear",
            elevation_sources: "synthetic".into(),
            method: "synthetic".into(),
            eirp_dbm: 10.,
            calibration_db: 0.,
            path_loss_db: 90.,
            receive_gain_dbi: 0.,
            receive_loss_db: 0.,
            received_dbm: -80.,
            modeled_floor_dbm: None,
            effective_floor_dbm: None,
            noise_source: "unknown",
        }));
        let report = Arc::new(report);
        let mut controls = Controls {
            study: Some(study),
            report: Some(report.clone()),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.);
        let mut frame = |events| {
            let mut action = None;
            let out = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200., 1500.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| action = controls.panel(ui),
            );
            (out, action)
        };
        let mut click = |label: &str| {
            frame(vec![egui::Event::PointerGone]);
            let output = frame(vec![]).0;
            let locate = |s: &str| {
                output.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) if t.galley.text().contains(s) => {
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                })
            };
            assert!(locate("915.001200 MHz").is_some());
            let pos = locate(label).unwrap();
            frame(vec![egui::Event::PointerMoved(pos)]);
            let mouse = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![mouse(true)]);
            frame(vec![mouse(false)]).1
        };
        assert!(matches!(
            click("Locate transmitter"),
            Some(Action::Center(1., 2.))
        ));
        assert!(matches!(
            click("Locate receiver"),
            Some(Action::Center(3., 4.))
        ));
        assert!(
            matches!(click("Export redacted CSV"),Some(Action::Csv(r)) if Arc::ptr_eq(&r,&report))
        );
    }

    #[test]
    fn field_review_cancels_queued_result_on_project_change() {
        let mut controls = Controls::default();
        let mut stamp = Stamp {
            noise: Default::default(),
            epoch: 1,
            authored: 1,
            topology: 0,
            frequency: 0,
            model: Default::default(),
        };
        controls.stamp = Some(stamp.clone());
        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        controls.pending = Some((cancel.clone(), rx));
        tx.send(Ok(Reply::Saved)).unwrap();
        stamp.authored += 1;
        controls.poll(&stamp);
        assert!(cancel.is_canceled() && controls.pending.is_none());
        assert!(controls.status.contains("Reload"));
    }
}
