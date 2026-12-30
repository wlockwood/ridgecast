//! Local inventory review. Both matching and preparation run on graph snapshots.
use super::*;
use crate::graph::inventory::{InventoryReview, Kind, preview_cancellable};
use crate::graph::routing::MeshNetwork;

const PAGE: usize = 16;

struct Preview {
    review: InventoryReview,
    labels: Vec<String>,
    selected: Vec<bool>,
    page: usize,
}

pub(crate) struct Dialog {
    epoch: u64,
    cancel: Arc<AtomicBool>,
    receiver: Option<mpsc::Receiver<Result<Preview, String>>>,
    preview: Option<Preview>,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // The receiver may still own a completed, unpolled review.
        let pending = (self.receiver.take(), self.preview.take());
        rayon::spawn(move || drop(pending));
    }
}

impl Preview {
    fn build(
        mesh: MeshNetwork,
        parsed: &crate::app::ui::BulkParseResult,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        if parsed.pattern_error.is_some()
            || parsed.invalid_rows != 0
            || !parsed.invalid_ranges.is_empty()
        {
            return Err("Correct inventory errors before reviewing.".into());
        }
        let review =
            preview_cancellable(&mesh, &parsed.inventory, &|| cancel.load(Ordering::Relaxed))?;
        let mut labels = Vec::new();
        for (index, row) in review.rows().iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Review canceled.".into());
            }
            let describe = |n: &crate::graph::models::NodeProfile| {
                format!(
                    "#{} {:?} ({}, {})",
                    n.id,
                    n.name.chars().take(512).collect::<String>(),
                    n.lat,
                    n.lon
                )
            };
            let mut label = format!(
                "{:?} · {:?} / {:?}  {}",
                row.kind, row.key.source, row.key.value, row.reason
            );
            if let Some(node) = &row.before {
                label.push_str(&format!("\n{}", describe(node)));
            }
            if let Some(node) = &row.after
                && row.kind != Kind::Unchanged
            {
                label.push_str(&format!("\n→ {}", describe(node)));
                for key in parsed.inventory[index].attributes.keys() {
                    let old = row.before.as_ref().and_then(|n| n.attributes.get(key));
                    let new = node.attributes.get(key);
                    if old != new {
                        let value = |v: Option<&String>| {
                            v.map_or("absent".into(), |s| {
                                format!("{:?}", s.chars().take(512).collect::<String>())
                            })
                        };
                        label.push_str(&format!("\n{key}: {} → {}", value(old), value(new)));
                    }
                }
            }
            labels.push(label);
        }
        Ok(Self {
            selected: vec![false; labels.len()],
            labels,
            review,
            page: 0,
        })
    }

    fn prepare(
        self,
        mut mesh: MeshNetwork,
        cancel: &AtomicBool,
    ) -> Result<PreparedBulkAdd, String> {
        let canceled = || cancel.load(Ordering::Relaxed);
        let delta = self
            .review
            .selected_cancellable(&self.selected, &canceled)?;
        delta.apply_cancellable(&mut mesh, &canceled)?;
        let (adds, updates) = delta.into_parts();
        if adds.is_empty() && updates.is_empty() {
            return Err("Choose at least one change.".into());
        }
        // A moved target changes the bearing of every radio aimed at it.
        // Imported batches refresh all links and coverage on undo/redo too.
        let command = if !adds.is_empty() || updates.iter().any(|(a, b)| a.rf_properties_changed(b))
        {
            NetworkCommand::MultipleNodesImported(
                adds.into_iter()
                    .map(|node| (None, node))
                    .chain(
                        updates
                            .into_iter()
                            .map(|(before, after)| (Some(before), after)),
                    )
                    .collect(),
            )
        } else {
            NetworkCommand::MultipleNodesEdited(updates)
        };
        Ok(PreparedBulkAdd {
            mesh,
            command,
            ids: Default::default(),
            view: None,
            report: None,
        })
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        ui.label("Select new sites and updates. Missing sites stay in your project. Resolve conflicts in the source or project before retrying.");
        let count = self.labels.len();
        let pages = count.div_ceil(PAGE);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.page > 0, egui::Button::new("Previous"))
                .on_hover_text("Review the previous page.")
                .on_disabled_hover_text("Already on the first page.")
                .clicked()
            {
                self.page -= 1;
            }
            ui.label(format!("Page {} of {pages} · {count} rows", self.page + 1));
            if ui
                .add_enabled(self.page + 1 < pages, egui::Button::new("Next"))
                .on_hover_text("Review the next page.")
                .on_disabled_hover_text("Already on the last page.")
                .clicked()
            {
                self.page += 1;
            }
            for (text, state) in [("Select page", true), ("Clear page", false)] {
                if ui
                    .button(text)
                    .on_hover_text("Change selections for eligible rows on this page only.")
                    .clicked()
                {
                    for i in self.page * PAGE..count.min((self.page + 1) * PAGE) {
                        self.selected[i] =
                            state && matches!(self.review.rows()[i].kind, Kind::New | Kind::Update);
                    }
                }
            }
        });
        egui::ScrollArea::vertical()
            .id_salt(("inventory", self.page))
            .max_height((ui.ctx().content_rect().height() * 0.5).max(80.))
            .show(ui, |ui| {
                for i in self.page * PAGE..count.min((self.page + 1) * PAGE) {
                    let enabled = matches!(self.review.rows()[i].kind, Kind::New | Kind::Update);
                    ui.add_enabled(
                        enabled,
                        egui::Checkbox::new(&mut self.selected[i], self.labels[i].as_str()),
                    )
                    .on_hover_text("Include this change in one undoable inventory refresh.")
                    .on_disabled_hover_text(
                        "Only new sites and unambiguous updates can be selected.",
                    );
                    ui.separator();
                }
            });
        let chosen = self.selected.iter().filter(|&&s| s).count();
        let remaining = self.review.remaining_capacity();
        let additions = self
            .selected
            .iter()
            .zip(self.review.rows())
            .filter(|(selected, row)| **selected && row.kind == Kind::New)
            .count();
        if additions > remaining {
            ui.label(format!("{additions} new sites selected. Choose at most {remaining} to stay within the 16,384-node limit. Updates are still allowed."));
        }
        ui.add_enabled(
            chosen > 0 && additions <= remaining,
            egui::Button::new(format!("Apply {chosen} changes")),
        )
        .on_hover_text("Recheck the selected sites and apply all changes together.")
        .on_disabled_hover_text(if additions > remaining {
            "Deselect new sites until the project fits."
        } else {
            "Select at least one new site or update."
        })
        .clicked()
    }
}

impl RidgeCastApp {
    /// Share only the catalogs and authored references required for ID
    /// reservation. Resolve them on the worker for both review and apply.
    fn inventory_snapshot(&self) -> Result<MeshNetwork, String> {
        let mut snapshot = self.mesh.graph_edit_snapshot();
        snapshot.config.facilities = self.mesh.config.facilities.clone();
        snapshot.config.directed_link_assumptions =
            self.mesh.config.directed_link_assumptions.clone();
        snapshot.config.alternatives = self.mesh.config.alternatives.clone();
        // The live selection is filtered to known nodes at open. The saved
        // selection can still reference missing IDs, so capture its two
        // bounded arrays directly without copying radio or terrain data.
        if let Some(saved) = &self.mesh.config.coverage_workspace {
            use crate::graph::inventory::MAX_PROJECT_NODES;
            if saved.selected_nodes.len() > MAX_PROJECT_NODES
                || saved.selection_order.len() > MAX_PROJECT_NODES
            {
                return Err("Saved coverage selection exceeds the 16,384-node inventory limit. Save a current selection before refreshing.".into());
            }
            let workspace = snapshot.config.coverage_workspace.get_or_insert_default();
            workspace.selected_nodes.clone_from(&saved.selected_nodes);
            workspace.selection_order.clone_from(&saved.selection_order);
            workspace.test_node.antenna_azimuth_target_id =
                saved.test_node.antenna_azimuth_target_id;
        }
        if let Some(target) = self.coverage_settings.test_node.antenna_azimuth_target_id {
            snapshot
                .config
                .coverage_workspace
                .get_or_insert_default()
                .test_node
                .antenna_azimuth_target_id = Some(target);
        }
        Ok(snapshot)
    }

    pub(super) fn start_inventory_review(
        &mut self,
        parsed: Arc<crate::app::ui::BulkParseResult>,
        ctx: &egui::Context,
    ) {
        self.flush_open_node_edit();
        self.commit_groups_edit();
        let mesh = match self.inventory_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.error_dialog = Some(error);
                return;
            }
        };
        let (tx, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.bulk_add.manager.inventory = Some(Dialog {
            epoch: self.network_document.epoch,
            cancel: cancel.clone(),
            receiver: Some(receiver),
            preview: None,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Preview::build(mesh, &parsed, &cancel));
            ctx.request_repaint();
        });
    }

    pub(super) fn show_inventory_review(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.bulk_add.manager.inventory.take() else {
            return;
        };
        if dialog.epoch != self.network_document.epoch {
            return;
        }
        if dialog.preview.is_none()
            && let Some(receiver) = &dialog.receiver
        {
            match receiver.try_recv() {
                Ok(Ok(answer)) => dialog.preview = Some(answer),
                Ok(Err(error)) => {
                    self.error_dialog = Some(error);
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error_dialog = Some("Inventory worker stopped.".into());
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let mut open = true;
        let mut apply = false;
        let mut back = false;
        egui::Window::new("Review Inventory")
            .open(&mut open)
            .default_width(600.)
            .show(ctx, |ui| {
                if let Some(preview) = &mut dialog.preview {
                    apply = preview.ui(ui);
                } else {
                    ui.spinner();
                    ui.label("Checking inventory keys…");
                }
                back = ui
                    .button("Back to table")
                    .on_hover_text("Cancel this review and return to the pasted table.")
                    .clicked();
            });
        if !open || back {
            return;
        }
        if apply {
            self.flush_open_node_edit();
            let mesh = match self.inventory_snapshot() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.bulk_add.manager.inventory = Some(dialog);
                    self.error_dialog = Some(error);
                    return;
                }
            };
            let Some(preview) = dialog.preview.take() else {
                return;
            };
            let (tx, receiver) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            self.bulk_add.submit = Some(BulkSubmit {
                inventory: true,
                epoch: dialog.epoch,
                authored_revision: self.network_document.authored_revision(),
                topology_revision: self.mesh.topology_revision(),
                cancel: cancel.clone(),
                receiver: Some(receiver),
            });
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(preview.prepare(mesh, &cancel));
                ctx.request_repaint();
            });
        } else {
            self.bulk_add.manager.inventory = Some(dialog);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use egui::{Event, Pos2};
    use std::time::{Duration, Instant};

    struct Screen {
        app: Box<RidgeCastApp>,
        ctx: egui::Context,
        labels: Vec<(String, Pos2)>,
        expected_error: Option<&'static str>,
    }
    impl Screen {
        fn frame(&mut self, events: Vec<Event>) {
            let mut input = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1300., 1050.),
                )),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(2.);
            let out = self
                .ctx
                .run_test_frame(input, |ui| self.app.show_bulk_add_nodes_dialog(ui));
            self.labels = out
                .shapes
                .into_iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(t) = shape.shape {
                        let rect = t.visual_bounding_rect().intersect(shape.clip_rect);
                        if rect.is_positive() {
                            return Some((t.galley.text().into(), rect.center()));
                        }
                    }
                    None
                })
                .collect();
            if let Some(error) = self.app.error_dialog.take() {
                assert!(
                    self.expected_error
                        .take()
                        .is_some_and(|s| error.contains(s)),
                    "{error}"
                );
            }
        }
        fn wait(&mut self, text: &str) -> Pos2 {
            let now = Instant::now();
            loop {
                self.frame(vec![]);
                if let Some((_, pos)) = self.labels.iter().find(|(s, _)| s.contains(text)) {
                    return *pos;
                }
                assert!(
                    now.elapsed() < Duration::from_secs(5),
                    "Missing {text} in {:?}",
                    self.labels
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn click(&mut self, label: &str) {
            self.wait(label);
            let pos = self.wait(label);
            self.frame(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(vec![Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: Default::default(),
                }]);
            }
        }
        fn load(&mut self, data: &str) {
            let dialog = &mut self.app.bulk_add;
            dialog.show_bulk_add_nodes_dialog = true;
            dialog.mode = BulkAddMode::TableColumns;
            dialog.text = format!("Source,Code,Latitude,Longitude,Name,Note,Legacy\n{data}");
            dialog.manager.text_rev += 1;
            self.frame(vec![]);
            use ColumnMapping::*;
            let dialog = &mut self.app.bulk_add;
            dialog.table.columns = vec![
                Source,
                ExternalId,
                Tag("lat"),
                Tag("lon"),
                Tag("name"),
                Attribute("Note".into()),
                LegacyId,
            ];
            dialog.manager.pattern_rev += 1;
            self.wait("inventory rows ready");
            self.click("Review Inventory");
            self.wait("Apply 0 changes");
        }
        fn apply(&mut self) {
            self.click("Select page");
            self.apply_selection();
        }
        fn apply_selection(&mut self) {
            self.click("Apply 2 changes");
            let now = Instant::now();
            while self.app.bulk_add.show_bulk_add_nodes_dialog {
                self.frame(vec![]);
                assert!(now.elapsed() < Duration::from_secs(5), "{:?}", self.labels);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn inventory_canceled_submit_retires_queued_graph_after_ui_returns() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let mesh = MeshNetwork::new();
        let cancel = Arc::new(AtomicBool::new(false));
        pool.install(|| {
            let (tx, receiver) = mpsc::channel();
            let job = BulkSubmit {
                inventory: true,
                epoch: 0,
                authored_revision: 0,
                topology_revision: 0,
                cancel: cancel.clone(),
                receiver: Some(receiver),
            };
            let prepared = PreparedBulkAdd {
                mesh: mesh.graph_edit_snapshot(),
                command: NetworkCommand::MultipleNodesAdded(vec![Default::default()]),
                ids: Default::default(),
                view: None,
                report: None,
            };
            assert!(tx.send(Ok(prepared)).is_ok());
            drop(job);
            assert!(cancel.load(Ordering::Relaxed));
            // Only one pool thread. Retirement work cannot run until this closure exits.
            assert_eq!(mesh.node_list_storage_probe().0, 2);
        });
        let start = Instant::now();
        while mesh.node_list_storage_probe().0 != 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(mesh.node_count(), 0);
    }

    #[test]
    fn local_update_inventory_offline_undo_redo() {
        const CHILD: &str = "RIDGECAST_TEST_INVENTORY_ROOT";
        let Some(path) = std::env::var_os(CHILD) else {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(root.path())
                .env(CHILD, root.path())
                .args([
                    "--exact",
                    "app::ui::menu_bar::inventory::tests::local_update_inventory_offline_undo_redo",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && log.contains("Inventory passed"),
                "{log}"
            );
            return;
        };
        let root = std::path::PathBuf::from(path);
        assert!(root.starts_with(std::env::temp_dir()));
        assert_eq!(
            root.canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        crate::shared_config::TEST_STORAGE
            .set(root.join("cache"))
            .unwrap();
        let settings = crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        };
        std::fs::write(
            "terrain_config.json",
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| {
            s.animation_time = 0.;
            s.interaction.tooltip_delay = 0.;
            s.interaction.tooltip_grace_time = 0.;
        });
        let mut screen = Screen {
            app: RidgeCastApp::prepare_test_desktop(&ctx),
            ctx,
            labels: Vec::new(),
            expected_error: None,
        };
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        assert!(screen.app.terrain_manager.config().downloads_offline);
        screen.app.mesh = MeshNetwork::new();
        let workspace = screen
            .app
            .mesh
            .config
            .coverage_workspace
            .get_or_insert_default();
        workspace.selected_nodes = vec![3];
        workspace.selection_order = vec![4];
        screen.app.mesh.config.directed_link_assumptions =
            vec![crate::analysis::assumptions::DirectedLinkAssumption {
                source_id: 1,
                target_id: 12,
                ..Default::default()
            }]
            .into();
        screen.app.mesh.add_node(crate::graph::models::NodeProfile {
            id: 12,
            name: "Old".into(),
            antenna_azimuth_target_id: Some(2),
            lat: 10.,
            lon: 20.,
            ..Default::default()
        });
        screen.load("Agency,001,10,20,Hill,keep,12\nAgency,1,10,21,East,retire,");
        assert!(screen.ctx.pixels_per_point() > 1.);
        let pos = screen.wait("Apply 0 changes");
        screen.frame(vec![Event::PointerMoved(pos)]);
        screen.wait("Select at least one");
        screen.frame(vec![Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }]);
        assert!(screen.ctx.memory(|m| m.focused().is_some()));
        // A newer selection can exceed the capture limit after review.
        screen.click("Select page");
        let review = |screen: &Screen| {
            let dialog = screen.app.bulk_add.manager.inventory.as_ref().unwrap();
            let preview = dialog.preview.as_ref().unwrap();
            (preview.labels.as_ptr(), preview.selected.clone())
        };
        let accepted = review(&screen);
        assert_eq!(accepted.1, [true, true]);
        let resize_order = |screen: &mut Screen, len| {
            let workspace = screen.app.mesh.config.coverage_workspace.as_mut().unwrap();
            workspace.selection_order.resize(len, 4);
        };
        resize_order(&mut screen, crate::graph::inventory::MAX_PROJECT_NODES + 1);
        screen.expected_error = Some("Saved coverage selection exceeds");
        screen.click("Apply 2 changes");
        assert!(screen.expected_error.is_none());
        assert!(screen.app.bulk_add.submit.is_none());
        assert_eq!(review(&screen), accepted);
        resize_order(&mut screen, 1);
        screen.apply_selection();
        assert_eq!(screen.app.mesh.node_count(), 2);
        assert!(screen.app.mesh.get_node(1).is_none());
        assert!(screen.app.mesh.get_node(2).is_none());
        assert!(screen.app.mesh.get_node(3).is_none());
        assert!(screen.app.mesh.get_node(4).is_none());
        assert!(screen.app.mesh.get_node(5).is_some());
        assert_eq!(
            screen
                .app
                .mesh
                .get_node(12)
                .unwrap()
                .external_key
                .as_ref()
                .unwrap()
                .value,
            "001"
        );
        screen.app.undo(&screen.ctx);
        assert_eq!(screen.app.mesh.node_count(), 1);
        assert!(screen.app.mesh.get_node(12).unwrap().external_key.is_none());
        screen.app.redo(&screen.ctx);
        assert_eq!(screen.app.mesh.node_count(), 2);
        let mut tracker = screen
            .app
            .mesh
            .nodes()
            .find(|n| n.name == "East")
            .unwrap()
            .clone();
        let tracker_id = tracker.id;
        tracker.antenna_azimuth_target_id = Some(12);
        tracker.antenna_directional = Some(true);
        screen.app.mesh.update_node(tracker_id, tracker);
        let azimuth = screen
            .app
            .mesh
            .resolve_node(tracker_id)
            .unwrap()
            .antenna_azimuth_deg;
        screen.app.mesh.add_node(crate::graph::models::NodeProfile {
            id: 14,
            lat: 10.1,
            lon: 21.1,
            ..Default::default()
        });
        let stale_link = crate::graph::models::DirectedLink {
            source_id: tracker_id,
            target_id: 14,
            path_loss_db: 100.,
            snr_db: 10.,
            rsl_dbm: -85.,
            receiver_noise: None,
            provenance: Default::default(),
        };
        screen.app.mesh.add_link(stale_link.clone());
        screen.app.selection.selected_nodes.insert(tracker_id);
        let version = screen.app.coverage_run.active_coverage_version;
        let moved = "Agency,001,11,20,Summit,,\nAgency,1,10,21,East,[clear],";
        screen.load(moved);
        screen.apply();
        assert_ne!(
            screen
                .app
                .mesh
                .resolve_node(tracker_id)
                .unwrap()
                .antenna_azimuth_deg,
            azimuth
        );
        assert_eq!(
            screen.app.mesh.link_count(),
            0,
            "B tracks A, so moving A invalidates B-C"
        );
        assert_ne!(screen.app.coverage_run.active_coverage_version, version);
        let site = screen.app.mesh.get_node(12).unwrap();
        assert_eq!(site.name, "Summit");
        assert_eq!(site.attributes["Note"], "keep");
        assert!(
            screen
                .app
                .mesh
                .nodes()
                .find(|n| n.name == "East")
                .unwrap()
                .attributes
                .is_empty()
        );
        screen.app.mesh.add_link(stale_link.clone());
        screen.app.undo(&screen.ctx);
        assert_eq!(screen.app.mesh.link_count(), 0);
        assert_eq!(screen.app.mesh.get_node(12).unwrap().name, "Hill");
        screen.app.mesh.add_link(stale_link.clone());
        screen.app.redo(&screen.ctx);
        assert_eq!(screen.app.mesh.link_count(), 0);
        assert_eq!(screen.app.mesh.get_node(12).unwrap().lat, 11.);
        screen.load(moved);
        screen.wait("Unchanged");
        screen.click("Select page");
        screen.wait("Apply 0 changes");
        screen.click("Back to table");
        let version = screen.app.coverage_run.active_coverage_version;
        screen.app.mesh.add_link(stale_link);
        screen.load("Agency,001,11,20,Ridge,,\nAgency,1,10,21,East,local,");
        screen.apply();
        assert_eq!(screen.app.coverage_run.active_coverage_version, version);
        assert_eq!(screen.app.mesh.link_count(), 1);
        screen.app.stop_calculations();
        eprintln!("Inventory passed");
    }
}
