//! Local project alternatives. A review never writes to the graph. Apply
//! replays the reviewed delta against a fresh capture on a worker.
use crate::{
    analysis::{
        alternative::{self, AlternativeV1, ApplyPreview, Catalog, SiteEdit, Values},
        finalists::VerifiedOption,
        jobs::CancellationToken,
    },
    app::RidgeCastApp,
    graph::{
        models::{NodeId, NodeProfile},
        routing::{MeshNetwork, NodeListIdentity},
    },
};
use eframe::egui;
use std::sync::{Arc, mpsc};

#[derive(Default)]
pub(super) struct Controls {
    epoch: u64,
    open: bool,
    name: String,
    reasons: String,
    selected: Option<u32>,
    compare: bool,
    #[cfg(test)]
    compare_response: Option<egui::Response>,
    draft: Vec<SiteEdit>,
    review: Option<(Stamp, Review)>,
    pending: Option<Pending>,
    status: String,
}

struct Stamp {
    project: ProjectStamp,
    coverage: crate::coverage_workspace::CoverageWorkspace,
    resolution_m: f64,
    range_m: f64,
}

#[derive(PartialEq)]
struct ProjectStamp {
    epoch: u64,
    revision: u64,
    topology: u64,
    graph: NodeListIdentity,
    next_id: NodeId,
    frequency: f64,
    catalog: Identity<Vec<AlternativeV1>>,
    systems: Identity<std::collections::HashMap<String, crate::graph::models::SystemProfile>>,
    groups: Identity<std::collections::HashMap<String, crate::graph::models::NodeGroup>>,
}

// A write-through catalog gesture might not have committed its history
// item yet. Weak identities detect replacement without retaining its data.
struct Identity<T>(std::sync::Weak<T>);
impl<T> PartialEq for Identity<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl ProjectStamp {
    fn capture(app: &RidgeCastApp) -> Self {
        Self {
            epoch: app.network_document.epoch,
            revision: app.network_document.authored_revision(),
            topology: app.mesh.topology_revision(),
            graph: app.mesh.node_list_identity(),
            next_id: app.mesh.next_node_id,
            frequency: app.mesh.frequency_mhz,
            catalog: Identity(Arc::downgrade(&app.mesh.config.alternatives)),
            systems: Identity(Arc::downgrade(&app.mesh.systems)),
            groups: Identity(Arc::downgrade(&app.mesh.groups)),
        }
    }
}

impl Stamp {
    fn capture(app: &RidgeCastApp) -> Self {
        Self {
            project: ProjectStamp::capture(app),
            coverage: app.coverage_workspace(),
            resolution_m: app.coverage_settings.hex_resolution_m,
            range_m: app.coverage_settings.range_m,
        }
    }

    // A coverage gesture writes through before the history revision changes.
    // Compare live calculation fields without cloning profiles or sorting the
    // selection per frame. Selection and display styling are outside the base.
    fn current(&self, app: &RidgeCastApp) -> bool {
        let settings = &app.coverage_settings;
        let saved = &self.coverage;
        self.project == ProjectStamp::capture(app)
            && self.resolution_m == settings.hex_resolution_m
            && self.range_m == settings.range_m
            && saved.algorithm == settings.algorithm
            && saved.mode == settings.mode
            && saved.merge_mode == settings.merge_mode
            && saved.test_node == settings.test_node
            && saved.land_cover == app.land_cover_config
            && saved.angular_resolution_deg == settings.angular_resolution_deg
            && saved.threshold_db == app.global_snr_threshold
            && saved.use_patterns == settings.use_patterns
    }
}

struct Pending {
    action: Action,
    stamp: Stamp,
    ctx: egui::Context,
    cancel: CancellationToken,
    rx: mpsc::Receiver<Result<Reply, String>>,
    verified: Option<Arc<VerifiedOption>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Review {
    id: u32,
    assigned: Vec<(NodeId, NodeId)>,
    changes: usize,
    details: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Draft,
    Build,
    Finalist,
    Duplicate,
    Rename,
    Remove,
    Review,
    Apply,
    Sheet,
    Freeze,
}
enum Reply {
    Saved(Catalog, u32),
    Removed(Catalog),
    Reviewed(Review),
    Apply(Box<ApplyPreview>),
    Copy(Arc<String>),
}

struct Request {
    action: Action,
    selected: Option<u32>,
    name: String,
    reasons: String,
    edits: Vec<SiteEdit>,
    assigned: Vec<(NodeId, NodeId)>,
}

impl Request {
    fn prepare(
        mut self,
        base: MeshNetwork,
        verified: Option<&VerifiedOption>,
        cancel: &CancellationToken,
    ) -> Result<Reply, String> {
        let canceled = || cancel.is_canceled();
        let catalog = &base.config.alternatives;
        let selected = || {
            catalog
                .iter()
                .find(|r| Some(r.id) == self.selected)
                .ok_or("Select an alternative.")
        };
        let preview = |option: &AlternativeV1| {
            alternative::preview_cancellable(&base, option, &canceled).map_err(|errors| {
                errors
                    .into_iter()
                    .map(|e| e.0)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        };
        if self.action == Action::Finalist {
            self.edits = alternative::finalist_edits(
                &base,
                verified.ok_or("Choose a current Full CPU row in Site Finder.")?,
            )?;
        }
        let mut option = match self.action {
            Action::Remove => {
                let id = selected()?.id;
                let mut rows = (**catalog).clone();
                rows.retain(|r| r.id != id);
                return Ok(Reply::Removed(rows.into()));
            }
            Action::Draft | Action::Build | Action::Finalist => {
                let option = AlternativeV1::new(&base, self.name.clone(), self.edits, &canceled)?;
                preview(&option)?;
                option
            }
            Action::Rename | Action::Duplicate => {
                let mut option = selected()?.clone();
                if self.action == Action::Duplicate {
                    option.id = AlternativeV1::next_id(&base)?
                }
                option.name = self.name;
                option
            }
            action => {
                let option = selected()?;
                let mut prepared = preview(option)?;
                if action == Action::Review {
                    let details = prepared
                        .changes
                        .iter()
                        .filter_map(|(_, node)| {
                            let radio = prepared.network.resolve_node(node.id)?;
                            Some(
                            format!(
                                "#{} · {} · {} m above {:?} · {} dBm TX · {} dBm RX sensitivity · {} dBi · {} dB loss",
                                node.id,node.name,radio.antenna_height_agl,radio.antenna_height_reference,radio.tx_power_dbm,radio.rx_sensitivity_dbm,radio.antenna_gain_dbi,radio.system_loss_db
                            ))
                        })
                        .collect();
                    return Ok(Reply::Reviewed(Review {
                        id: option.id,
                        assigned: prepared.assigned,
                        changes: prepared.changes.len(),
                        details,
                    }));
                }
                if prepared.assigned != self.assigned {
                    return Err("Proposed IDs changed. Review again.".into());
                }
                if canceled() {
                    return Err("Canceled.".into());
                }
                return match action {
                    Action::Apply if prepared.changes.is_empty() => {
                        Err("This option matches the current network.".into())
                    }
                    Action::Apply => Ok(Reply::Apply(Box::new(prepared))),
                    Action::Sheet => alternative::decision_sheet_cancellable(
                        &base, option, &prepared, verified, &canceled,
                    )
                    .map(|s| Reply::Copy(s.into())),
                    Action::Freeze => {
                        prepared.network.config.alternatives = Default::default();
                        let mut detached = prepared.network.to_state();
                        // Top-level project rows explicitly opt into private
                        // inventory bindings. Clipboard copies never do.
                        for node in &mut detached.nodes {
                            if canceled() {
                                return Err("Canceled.".into());
                            }
                            node.external_key = None;
                        }
                        crate::network_file::serialize_network_state(&detached, true)
                            .map(|s| Reply::Copy(s.into()))
                    }
                    _ => Err("Unsupported alternative operation.".into()),
                };
            }
        };
        option.reasons = self.reasons;
        let id = option.id;
        let mut updated = (**catalog).clone();
        if let Some(old) = updated.iter_mut().find(|r| r.id == id) {
            *old = option
        } else {
            updated.push(option)
        }
        alternative::validate_catalog(&updated)?;
        Ok(Reply::Saved(Arc::new(updated), id))
    }
}

impl RidgeCastApp {
    fn alternative_available(&self) -> bool {
        !self.is_online_network()
            && !self.network_document.loading
            && self.network_document.transition.is_none()
            && !self.document_ui_sealed()
            && !self.local_data.workspace_restore_pending()
    }

    fn start_alternative(&mut self, action: Action, ctx: &egui::Context) -> Result<(), String> {
        if !self.alternative_available() || self.analysis.alternatives.pending.is_some() {
            return Err("Finish the current operation first.".into());
        }
        let state = &self.analysis.alternatives;
        let stamp = Stamp::capture(self);
        let mut assigned = vec![];
        if matches!(action, Action::Apply | Action::Sheet | Action::Freeze) {
            let review = state
                .review
                .as_ref()
                .filter(|(s, r)| s.current(self) && Some(r.id) == state.selected)
                .ok_or("The document changed. Review changes again.")?;
            assigned = review.1.assigned.clone();
        }
        let edits = match action {
            Action::Build => {
                let (display, index) = self
                    .current_build_row()
                    .ok_or("Select a current build row.")?;
                let hosts = display.table.proposals.keys().copied().collect::<Vec<_>>();
                alternative::membership(&self.mesh, &hosts, &display.table.rows[index].sites)?
            }
            Action::Draft => state.draft.clone(),
            _ => vec![],
        };
        let request = Request {
            action,
            selected: state.selected,
            name: state.name.trim().to_owned(),
            reasons: state.reasons.clone(),
            edits,
            assigned,
        };
        let verified = if matches!(action, Action::Finalist | Action::Sheet) {
            self.finalist_preview().cloned().map(Arc::new)
        } else {
            None
        };
        let source = self.capture_document().into_alternative_source();
        let (tx, rx) = mpsc::channel();
        let job = Pending {
            action,
            stamp,
            ctx: ctx.clone(),
            cancel: CancellationToken::new(),
            rx,
            verified: verified.clone(),
        };
        let cancel = job.cancel.clone();
        let wake = ctx.clone();
        std::thread::Builder::new()
            .name("build-alternative".into())
            .spawn(move || {
                let reply = request.prepare(source, verified.as_deref(), &cancel);
                if !cancel.is_canceled() {
                    let _ = tx.send(reply);
                    wake.request_repaint();
                }
            })
            .map_err(|e| e.to_string())?;
        let state = &mut self.analysis.alternatives;
        state.pending = Some(job);
        state.status.clear();
        if !matches!(action, Action::Sheet | Action::Freeze) {
            state.review = None;
        }
        Ok(())
    }

    pub(super) fn poll_alternatives(&mut self) {
        let epoch = self.network_document.epoch;
        if self.analysis.alternatives.epoch != epoch {
            self.analysis.alternatives = Controls {
                epoch,
                ..Default::default()
            };
        }
        let Some(job) = self.analysis.alternatives.pending.as_ref() else {
            return;
        };
        let changed = !job.stamp.current(self)
            || !self.alternative_available()
            || job.verified.as_ref().is_some_and(|row| {
                self.finalist_preview().is_none_or(|live| {
                    !Arc::ptr_eq(&row.grid, &live.grid) || row.sites != live.sites
                })
            });
        let reply = if changed {
            Err("Project or verification changed. Please review again.".into())
        } else {
            match job.rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Alternative worker stopped.".into()),
                Ok(reply) => reply,
            }
        };
        let Some(job) = self.analysis.alternatives.pending.take() else {
            return;
        };
        let status = match reply {
            Err(e) => e,
            Ok(Reply::Removed(catalog)) => {
                self.record_alternatives(catalog);
                self.analysis.alternatives.selected = None;
                "Removed the saved option. Undo restores it.".into()
            }
            Ok(Reply::Saved(catalog, id)) => {
                self.record_alternatives(catalog);
                let state = &mut self.analysis.alternatives;
                state.selected = Some(id);
                if job.action == Action::Draft {
                    state.draft.clear();
                }
                "Saved in the project. Use File → Save to write it to disk.".into()
            }
            Ok(Reply::Reviewed(review)) => {
                self.analysis.alternatives.review = Some((Stamp::capture(self), review));
                "Review every change before Apply. Radio overrides still take priority over system settings.".into()
            }
            Ok(Reply::Apply(preview)) => {
                self.record_alternative_application(*preview, &job.ctx);
                "Applied as one undoable edit. Recalculate and verify before deployment.".into()
            }
            Ok(Reply::Copy(text)) => {
                if self.analysis.clipboard_rx.is_some() {
                    "Clipboard busy. Try again.".into()
                } else {
                    self.copy_analysis_text(text, &job.ctx);
                    "Copy requested. Check for clipboard errors.".into()
                }
            }
        };
        self.analysis.alternatives.status = status;
    }

    pub(super) fn alternative_controls(&mut self, ui: &mut egui::Ui) {
        let mut action = None;
        if !self.alternative_available() {
            ui.weak("Saved alternatives require a local project ready for editing.");
            return;
        }
        let busy = self.analysis.alternatives.pending.is_some();
        let build = self.current_build_row().is_some();
        let finalist = self.finalist_preview().is_some();
        let current = self
            .analysis
            .alternatives
            .review
            .as_ref()
            .is_some_and(|(stamp, _)| stamp.current(self));
        let catalog = &self.mesh.config.alternatives;
        let state = &mut self.analysis.alternatives;
        let mut cancel = false;
        if ui
            .add(crate::app::ui::selection_button(
                state.open,
                format!("Saved alternatives ({})", catalog.len()),
            ))
            .on_hover_text(
                "Save, compare or review named alternatives before changing a local project.",
            )
            .clicked()
        {
            state.open = !state.open;
        }
        if !state.open {
            return;
        }
        ui.add_enabled_ui(!busy, |ui| {
            ui.label("Name and decision reasons");
            ui.text_edit_singleline(&mut state.name)
                .on_hover_text("Enter a new name before saving, duplicating or renaming an alternative.");
            ui.add(egui::TextEdit::multiline(&mut state.reasons).desired_rows(2))
                .on_hover_text("Record constraints, reasons for your choice and missing evidence.");
            ui.horizontal_wrapped(|ui| {
                if button(ui,build,"Save build row",
                    "Save the chosen membership. Omitted proposals will be disabled.",
                    "Select a current row in Compare Builds.").clicked() {
                    action=Some(Action::Build);
                }
                if button(ui,finalist,"Save Full CPU row",
                    "Save membership and new radios from the selected verified finalist.",
                    "Open Site Finder and select a current Full CPU finalist.").clicked() {
                    action=Some(Action::Finalist);
                }
                if ui.button("Add repeater")
                    .on_hover_text("Draft a repeater. The project assigns a free ID at review.")
                    .clicked() {
                    let key=(1..=2).find(|id|
                        !state.draft.iter().any(|e|matches!(e,SiteEdit::Add{node} if node.id==*id)));
                    if let Some(id)=key.filter(|_|state.draft.len()<alternative::MAX_EDITS) {
                        let node=NodeProfile{id,name:format!("Proposal {id}"),..Default::default()};
                        state.draft.push(SiteEdit::Add{node:Box::new(node)});
                    } else {
                        state.status="Limit reached. Up to two additions and twelve total edits.".into();
                    }
                }
                let selected=&self.selection.selected_nodes;
                if button(ui,selected.len()==1,"Edit selected site",
                    "Draft changes to the selected site without editing the project.",
                    "Select one existing site on the map.").clicked()
                    && let Some(site)=selected.iter().next().and_then(|id|self.mesh.get_node(*id)) {
                    let exists=state.draft.iter().any(|e|
                        matches!(e,SiteEdit::Change{id,..} if *id==site.id));
                    if state.draft.len()<alternative::MAX_EDITS && !exists{
                        state.draft.push(SiteEdit::change(site,site));
                    } else {
                        state.status="Already in the draft or edit limit reached.".into();
                    }
                }
            });
            if !state.draft.is_empty() {
                for (i,edit) in state.draft.iter_mut().enumerate() {
                    ui.push_id(i,|ui|draft_controls(ui,edit,&self.mesh));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Save draft")
                        .on_hover_text("Save only these draft edits as a new alternative.").clicked() {
                        action=Some(Action::Draft);
                    }
                    if ui.button("Discard draft")
                        .on_hover_text("Clear proposed edits and keep every saved option.").clicked() {
                        state.draft.clear();
                    }
                });
            }
            for row in catalog.iter() {
                let label=format!("{} · {}",row.id,row.name);
                if ui.add(crate::app::ui::selection_button(state.selected == Some(row.id), label))
                    .on_hover_text("Choose this alternative and load its name and reasons.").clicked() {
                    state.selected=Some(row.id);
                    state.name.clone_from(&row.name);
                    state.reasons.clone_from(&row.reasons);
                    state.review=None;
                    state.status.clear();
                }
                if state.compare || state.selected==Some(row.id) {
                    ui.label(&row.reasons);
                    for edit in &row.edits {
                        ui.small(edit.summary());
                    }
                }
            }
            let chosen=state.selected.is_some_and(|id|catalog.iter().any(|row|row.id==id));
            ui.horizontal_wrapped(|ui| {
                let compare = ui.checkbox(&mut state.compare, "Compare")
                    .on_hover_text("Show all saved changes and reasons together. Results stay separate.");
                #[cfg(test)]
                {
                    state.compare_response = Some(compare.clone());
                }
                if compare.clicked() {
                    state.status.clear();
                }
                for (kind,title,help) in [
                    (Action::Duplicate,"Duplicate","Copy the edits and baseline under a new ID and the entered name."),
                    (Action::Rename,"Rename","Update the name and reasons without changing the baseline."),
                    (Action::Remove,"Remove","Remove only this saved option. Undo restores it."),
                    (Action::Review,"Review changes","Validate the selected option and show the affected IDs.")
                ] {
                    if button(ui,chosen,title,help,"Select a saved alternative.").clicked() {
                        action=Some(kind);
                    }
                }
            });
            if let Some((_,review))=&state.review {
                let valid=current && state.selected==Some(review.id);
                if !valid {
                    ui.label("Project changed. Review again.");
                }
                ui.label(format!("{} affected sites",review.changes));
                for (proposal,id) in &review.assigned {
                    ui.label(format!("Proposal #{proposal} → new site #{id}"));
                }
                for detail in &review.details {
                    ui.small(detail);
                }
                ui.horizontal_wrapped(|ui| {
                    if button(ui,valid&&review.changes>0,"Apply",
                        "Recheck and apply this review as one undo item. No project file is overwritten.",
                        "Review a valid option with at least one change.").clicked() {
                        action=Some(Action::Apply);
                    }
                    if button(ui,valid,"Copy decision sheet",
                        "Copy JSON with site details, changes and matching Full CPU evidence if selected.",
                        "Review the current base first.").clicked(){
                        action=Some(Action::Sheet);
                    }
                    if button(ui,valid,"Copy frozen network",
                        "Copy JSON including locations and settings. Excludes inventory bindings, results and alternatives.",
                        "Review the current base first.").clicked(){
                        action=Some(Action::Freeze);
                    }
                });
            }
        });
        if busy {
            ui.spinner();
        }
        if busy || state.review.is_some() {
            cancel = ui
                .button("Cancel")
                .on_hover_text(
                    "Close review and discard any pending operation without applying changes.",
                )
                .clicked();
        }
        if !state.status.is_empty() {
            ui.label(&state.status);
        }
        if cancel {
            state.review = None;
            state.pending = None;
            state.status = "Canceled.".into();
        } else if let Some(action) = action
            && let Err(e) = self.start_alternative(action, ui.ctx())
        {
            self.analysis.alternatives.status = e;
        }
    }
}

fn button(
    ui: &mut egui::Ui,
    enabled: bool,
    label: &str,
    help: &str,
    blocked: &str,
) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(label))
        .on_hover_text(help)
        .on_disabled_hover_text(blocked)
}

fn draft_controls(ui: &mut egui::Ui, edit: &mut SiteEdit, mesh: &MeshNetwork) {
    let mut next = match edit {
        SiteEdit::Change { id, proposed, .. } => {
            ui.label(format!("Edit #{id}"));
            proposed.clone()
        }
        SiteEdit::Add { node } => {
            ui.text_edit_singleline(&mut node.name)
                .on_hover_text("New repeater name.");
            Values::from(&**node)
        }
    };
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut next.enabled, "Enabled")
            .on_hover_text("Include this site in calculations after Apply.");
        ui.add(
            egui::DragValue::new(&mut next.lat)
                .prefix("Lat ")
                .speed(0.0001)
                .range(-90.0..=90.0),
        )
        .on_hover_text("Latitude in decimal degrees.");
        ui.add(
            egui::DragValue::new(&mut next.lon)
                .prefix("Lon ")
                .speed(0.0001)
                .range(-180.0..=180.0),
        )
        .on_hover_text("Longitude in decimal degrees.");
        let mut custom = next.height_m.is_some();
        if ui
            .checkbox(&mut custom, "Height override")
            .on_hover_text("Override the system height. Keep the site's height reference.")
            .changed()
        {
            next.height_m = custom.then_some(10.);
        }
        if let Some(height) = &mut next.height_m {
            ui.add(egui::DragValue::new(height).suffix(" m").range(0.1..=3000.))
                .on_hover_text("Antenna height above the configured reference, in metres.");
        }
        egui::ComboBox::from_id_salt("system")
            .selected_text(next.system.as_deref().unwrap_or("No system"))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut next.system, None, "No system")
                    .on_hover_text("Use node overrides and default radio values.");
                for id in mesh.systems.keys() {
                    ui.selectable_value(&mut next.system, Some(id.clone()), id)
                        .on_hover_text("Assign this project system and retain node overrides.");
                }
            })
            .response
            .on_hover_text("Choose the radio system for this alternative.");
    });
    match edit {
        SiteEdit::Change { proposed, .. } => *proposed = next,
        SiteEdit::Add { node } => next.write(node),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use std::time::{Duration, Instant};

    fn frame(
        app: &mut RidgeCastApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900., 1500.),
                )),
                time: Some(ctx.input(|i| i.time) + 0.3),
                events,
                ..Default::default()
            },
            |ui| {
                ui.add_space(16.);
                app.alternative_controls(ui);
            },
        )
    }
    fn hover(app: &mut RidgeCastApp, ctx: &egui::Context, label: &str) -> egui::Pos2 {
        frame(app, ctx, vec![]);
        let out = frame(app, ctx, vec![]);
        let pos = out
            .shapes
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(t) = &s.shape
                    && t.galley.text().starts_with(label)
                {
                    Some(t.visual_bounding_rect().center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                panic!(
                    "Control {label} missing. {}. Visible {:?}",
                    app.analysis.alternatives.status,
                    out.shapes
                        .iter()
                        .filter_map(|s| if let egui::Shape::Text(t) = &s.shape {
                            Some(t.galley.text())
                        } else {
                            None
                        })
                        .collect::<Vec<_>>()
                )
            });
        frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
        pos
    }
    fn click(app: &mut RidgeCastApp, ctx: &egui::Context, label: &str) {
        let pos = hover(app, ctx, label);
        for pressed in [true, false] {
            frame(
                app,
                ctx,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }
    fn finish(app: &mut RidgeCastApp) {
        let stop = Instant::now() + Duration::from_secs(10);
        while app.analysis.alternatives.pending.is_some() {
            app.poll_alternatives();
            assert!(Instant::now() < stop);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn alternative_desktop_review_cancel_apply_undo_redo() {
        const CHILD: &str = "RIDGECAST_ALTERNATIVE_CHILD";
        let Some(root) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let out=std::process::Command::new(std::env::current_exe().unwrap()).current_dir(dir.path()).env(CHILD,dir.path())
                .args(["--exact","app::ui::analysis_panel::alternatives::tests::alternative_desktop_review_cancel_apply_undo_redo","--nocapture"]).output().unwrap();
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(root).canonicalize().unwrap();
        assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        assert_eq!(
            root,
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        crate::shared_config::TEST_STORAGE
            .set(root.join("cache"))
            .unwrap();
        std::fs::write(
            "terrain_config.json",
            serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
                downloads_offline: true,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
        app.stop_calculations();
        app.mesh = MeshNetwork::new();
        app.reset_network_document();
        assert!(app.alternative_available());
        app.reset_history();
        app.selection.selected_nodes.clear();
        app.poll_alternatives();
        let site = NodeProfile {
            id: 1,
            name: "Existing".into(),
            external_key: Some(crate::graph::inventory::ExternalKey {
                source: "inventory-source-canary".into(),
                value: "inventory-value-canary".into(),
            }),
            lat: 1.,
            ..Default::default()
        };
        app.mesh.add_node(site.clone());
        app.mesh.next_node_id = 2;
        ctx.set_pixels_per_point(2.);
        click(&mut app, &ctx, "Saved alternatives");
        assert!(app.analysis.alternatives.open);
        click(&mut app, &ctx, "Review changes");
        assert!(app.analysis.alternatives.pending.is_none());
        hover(&mut app, &ctx, "Review changes");
        assert!((0..8).any(|_|frame(&mut app,&ctx,vec![]).shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("Select a saved alternative")))));
        click(&mut app, &ctx, "Add repeater");
        app.selection.selected_nodes.insert(1);
        click(&mut app, &ctx, "Edit selected site");
        let state = &mut app.analysis.alternatives;
        assert_eq!(state.draft.len(), 2);
        let SiteEdit::Change { proposed, .. } = &mut state.draft[1] else {
            panic!("missing selected site")
        };
        proposed.enabled = false;
        proposed.height_m = Some(12.);
        proposed.lat = 1.5;
        proposed.system = app.mesh.systems.keys().next().cloned();
        state.name = "Bridge".into();
        click(&mut app, &ctx, "Save draft");
        finish(&mut app);
        assert_eq!(
            app.mesh.config.alternatives.len(),
            1,
            "{}",
            app.analysis.alternatives.status
        );
        app.analysis.alternatives.name = "Second".into();
        click(&mut app, &ctx, "Duplicate");
        finish(&mut app);
        assert_eq!(app.mesh.config.alternatives.len(), 2);
        app.analysis.alternatives.name = "Fallback".into();
        click(&mut app, &ctx, "Rename");
        finish(&mut app);
        assert_eq!(app.mesh.config.alternatives[1].name, "Fallback");
        click(&mut app, &ctx, "Compare");
        assert!(app.analysis.alternatives.compare);
        frame(&mut app, &ctx, vec![]);
        app.analysis
            .alternatives
            .compare_response
            .as_ref()
            .unwrap()
            .request_focus();
        frame(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!app.analysis.alternatives.compare);
        // Simultaneous editor gestures are already reflected in the live
        // mesh. Read-only commands must not bank or discard either gesture.
        let mut old = site.clone();
        old.name = "Before editing".into();
        app.node_edit.node_edit_baseline = Some((1, old.clone()));
        app.node_edit.editing_node = Some((1, site.clone(), site.clone()));
        let mut old_systems = (*app.mesh.systems).clone();
        old_systems.values_mut().next().unwrap().name = "Previous system".into();
        let old_systems = Arc::new(old_systems);
        app.node_edit.systems_edit_baseline = Some(old_systems.clone());
        app.history
            .redo_stack
            .push(crate::app::NetworkCommand::NodeAdded(site.clone()));
        let before = (
            app.history.undo_stack.len(),
            app.history.redo_stack.len(),
            app.network_document.authored_revision(),
        );
        let assert_pure = |app: &RidgeCastApp| {
            assert_eq!(
                before,
                (
                    app.history.undo_stack.len(),
                    app.history.redo_stack.len(),
                    app.network_document.authored_revision()
                )
            );
            assert_eq!(
                app.node_edit.node_edit_baseline.as_ref(),
                Some(&(1, old.clone()))
            );
            assert_eq!(
                app.node_edit.systems_edit_baseline.as_ref(),
                Some(&old_systems)
            );
        };
        click(&mut app, &ctx, "Review changes");
        finish(&mut app);
        assert_pure(&app);
        assert!(
            app.analysis.alternatives.review.is_some(),
            "{}",
            app.analysis.alternatives.status
        );
        click(&mut app, &ctx, "Cancel");
        assert_pure(&app);
        assert!(app.analysis.alternatives.review.is_none());
        assert_eq!(app.mesh.get_node(1), Some(&site));
        let depth = app.history.undo_stack.len();
        app.start_alternative(Action::Review, &ctx).unwrap();
        finish(&mut app);
        for action in [Action::Sheet, Action::Freeze] {
            app.start_alternative(action, &ctx).unwrap();
            let pending = app.analysis.alternatives.pending.take().unwrap();
            assert!(matches!(
                pending
                    .rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap(),
                Reply::Copy(_)
            ));
            assert_pure(&app);
        }
        let request = Request {
            action: Action::Freeze,
            selected: Some(2),
            name: String::new(),
            reasons: String::new(),
            edits: vec![],
            assigned: vec![(1, 2)],
        };
        let source = app.capture_document().into_alternative_source();
        let Reply::Copy(json) = request.prepare(source, None, &Default::default()).unwrap() else {
            panic!("no detached variant")
        };
        let project =
            crate::network_file::serialize_network_state(&app.mesh.to_state(), true).unwrap();
        let (variant, _) = crate::network_file::deserialize_network_state(&json, true).unwrap();
        for private in ["inventory-source-canary", "inventory-value-canary"] {
            assert!(project.contains(private));
            assert!(!json.contains(private));
        }
        assert!(variant.get_node(1).unwrap().external_key.is_none());
        assert_eq!(app.mesh.get_node(1), Some(&site));
        let mut bound_site = variant.get_node(1).unwrap().clone();
        bound_site.external_key = site.external_key.clone();
        assert!(variant.get_node(2).is_some() && variant.config.alternatives.is_empty());
        assert_eq!(app.mesh.node_count(), 1);
        app.start_alternative(Action::Apply, &ctx).unwrap();
        app.mesh.frequency_mhz += 1.;
        finish(&mut app);
        assert_pure(&app);
        assert_eq!(app.history.undo_stack.len(), depth);
        assert_eq!(app.mesh.get_node(1), Some(&site));
        app.start_alternative(Action::Review, &ctx).unwrap();
        finish(&mut app);
        assert!(app.analysis.alternatives.review.is_none());
        assert!(app.analysis.alternatives.status.contains("changed"));
        app.mesh.frequency_mhz -= 1.;
        app.start_alternative(Action::Review, &ctx).unwrap();
        finish(&mut app);
        let range = app.coverage_settings.range_m;
        let opacity = app.coverage_settings.opacity;
        app.coverage_settings.opacity = 0.25;
        app.begin_coverage_edit();
        app.start_alternative(Action::Apply, &ctx).unwrap();
        // Range has changed but pointer release has not banked the gesture.
        app.coverage_settings.range_m += 1.;
        finish(&mut app);
        assert_pure(&app);
        assert!(app.analysis.alternatives.status.contains("changed"));
        assert!(app.coverage_settings.edit_baseline.is_some());
        assert_eq!(app.mesh.get_node(1), Some(&site));
        app.coverage_settings.range_m = range;
        app.flush_coverage_edit();
        app.coverage_settings.opacity = opacity;
        app.start_alternative(Action::Review, &ctx).unwrap();
        finish(&mut app);
        click(&mut app, &ctx, "Apply");
        finish(&mut app);
        assert_eq!(
            app.history.undo_stack.len(),
            depth + 3,
            "{}",
            app.analysis.alternatives.status
        );
        assert_eq!(app.mesh.get_node(1), Some(&bound_site));
        assert_eq!(app.mesh.get_node(2), variant.get_node(2));
        app.undo(&ctx);
        assert!(
            matches!(app.history.undo_stack.last(),Some(crate::app::NetworkCommand::SystemsChanged{before,..}) if *before==old_systems)
        );
        assert_eq!(app.mesh.get_node(1), Some(&site));
        assert!(app.mesh.get_node(2).is_none());
        app.redo(&ctx);
        assert_eq!(app.mesh.get_node(1), Some(&bound_site));
        assert_eq!(app.mesh.get_node(2), variant.get_node(2));
        assert_eq!(app.mesh.config.alternatives.len(), 2);
        app.start_alternative(Action::Remove, &ctx).unwrap();
        finish(&mut app);
        assert_eq!(app.mesh.config.alternatives.len(), 1);
        app.undo(&ctx);
        assert_eq!(app.mesh.config.alternatives[1].name, "Fallback");
        app.stop_calculations();
    }
}
