use std::path::{Path, PathBuf};
use std::sync::mpsc;

use eframe::egui;

use crate::engine::download_tracker::{DownloadControlState, control_state};

use super::CancellationToken;
use super::offline::{self, CatalogRegion, Installed};

pub(super) fn work_offline() -> bool {
    control_state() == DownloadControlState::Offline
}

#[derive(Default)]
pub(super) struct RoadData {
    root: Option<PathBuf>,
    installed: Option<Installed>,
    catalog: Vec<CatalogRegion>,
    show_catalog: bool,
    filter: String,
    selected_region: Option<usize>,
    pending: Option<Pending>,
    error: Option<String>,
}

enum Event {
    Status(&'static str),
    Done(Result<Outcome, String>),
}

enum Outcome {
    Inspected(Option<Installed>),
    Catalog(Vec<CatalogRegion>),
    Installed(Installed),
    Dismissed,
}

struct Pending {
    cancel: CancellationToken,
    receiver: mpsc::Receiver<Event>,
    status: &'static str,
    cancellable: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl RoadData {
    pub(super) fn available_root(&self) -> Option<PathBuf> {
        (self.installed.is_some() && self.pending.is_none())
            .then(|| self.root.clone())
            .flatten()
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        status: &'static str,
        cancellable: bool,
        job: impl FnOnce(&CancellationToken, &dyn Fn(&'static str)) -> Result<Outcome, String>
        + Send
        + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let ctx = ctx.clone();
        self.error = None;
        self.pending = Some(Pending {
            cancel,
            receiver,
            status,
            cancellable,
        });
        std::thread::spawn(move || {
            let progress = |status| {
                let _ = sender.send(Event::Status(status));
                ctx.request_repaint();
            };
            let result = job(&worker_cancel, &progress);
            let _ = sender.send(Event::Done(result));
            ctx.request_repaint();
        });
    }

    /// A change to the cache root or a successful install invalidates a local route.
    pub(super) fn poll(&mut self, root: &Path, active: bool, ctx: &egui::Context) -> bool {
        let changed = self.root.as_deref().is_some_and(|current| current != root);
        if changed {
            *self = Self::default();
        }
        if self.root.is_none() && active {
            self.root = Some(root.to_path_buf());
            let root = root.to_owned();
            self.start(
                ctx,
                "Checking for installed road data…",
                false,
                move |_, _| offline::installed(&root).map(Outcome::Inspected),
            );
        }
        changed | self.receive()
    }

    fn receive(&mut self) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        let result = loop {
            match pending.receiver.try_recv() {
                Ok(Event::Status(status)) => pending.status = status,
                Ok(Event::Done(result)) => break result,
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break Err("The road data job ended unexpectedly.".into());
                }
            }
        };
        let canceled = pending.cancel.is_canceled();
        self.pending = None;
        match result {
            Ok(Outcome::Installed(region)) => {
                // Once cache publication began, a late cancel can still have
                // installed the complete region. Reflect the disk truth.
                self.installed = Some(region);
                self.show_catalog = false;
                true
            }
            Ok(Outcome::Inspected(region)) => {
                self.installed = region;
                false
            }
            Ok(Outcome::Catalog(regions)) if !canceled => {
                self.catalog = regions;
                false
            }
            Err(error) if !canceled => {
                self.error = Some(error);
                false
            }
            _ => false,
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, routing: bool) {
        if let Some(meta) = &self.installed {
            ui.label(format!("Offline roads: {}", meta.name));
        }
        if let Some(pending) = &self.pending {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                let canceled = pending.cancel.is_canceled();
                ui.label(if canceled { "Canceling road data…" } else { pending.status });
                if pending.cancellable && !canceled && ui.button("Cancel")
                    .on_hover_text("Stop preparing or downloading road data. A completed installation is kept.")
                    .clicked()
                {
                    pending.cancel.cancel();
                }
            });
        } else if let Some(root) = self.root.clone() {
            if self.installed.is_none() {
                ui.label("No offline road data installed.");
            }
            let enabled = !routing;
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(enabled && !work_offline(), egui::Button::new("Download road data…"))
                    .on_hover_text("Choose a region to download from Geofabrik. Only the region is requested.")
                    .on_disabled_hover_text("Finish directions and turn off Work offline to download road data.")
                    .clicked()
                {
                    self.show_catalog = !self.show_catalog;
                    if self.show_catalog && self.catalog.is_empty() {
                        self.start(ui.ctx(), "Loading the Geofabrik region list…", true, |cancel, _| {
                            offline::fetch_catalog(cancel).map(Outcome::Catalog)
                        });
                    }
                }
                if ui.add_enabled(enabled, egui::Button::new("Import road data…"))
                    .on_hover_text("Build offline roads from an existing regional OpenStreetMap .osm.pbf file.")
                    .on_disabled_hover_text("Finish or cancel the current directions request first.")
                    .clicked()
                {
                    let root = root.clone();
                    self.start(ui.ctx(), "Choose an OpenStreetMap extract…", true, move |cancel, progress| {
                        let picker = rfd::AsyncFileDialog::new().add_filter("OpenStreetMap PBF", &["pbf"]);
                        let Some(file) = pollster::block_on(picker.pick_file()) else { return Ok(Outcome::Dismissed) };
                        offline::exclusive(|| offline::import(&root, file.path(), cancel, progress).map(Outcome::Installed))
                    });
                }
            });
            if self.show_catalog && !self.catalog.is_empty() {
                self.catalog_ui(ui, root, enabled && !work_offline());
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    fn catalog_ui(&mut self, ui: &mut egui::Ui, root: PathBuf, enabled: bool) {
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Find a region"))
            .on_hover_text("Filter Geofabrik's regions by name or region ID.");
        let filter = self.filter.trim().to_lowercase();
        let selected = self
            .selected_region
            .and_then(|index| self.catalog.get(index));
        egui::ComboBox::from_id_salt("offline_road_region")
            .selected_text(selected.map_or("Choose a region", |region| region.name.as_str()))
            .show_ui(ui, |ui| {
                for (index, region) in self.catalog.iter().enumerate() {
                    if region.name.to_lowercase().contains(&filter) || region.id.contains(&filter) {
                        let label = format!("{} ({})", region.name, region.id);
                        ui.selectable_value(&mut self.selected_region, Some(index), label)
                            .on_hover_text("Select this Geofabrik road extract.");
                    }
                }
            })
            .response
            .on_hover_text("Choose the region containing the entire drive.");
        ui.weak(if self.installed.is_some() {
            "Install replaces the active region. Extracts are limited to 512 MiB."
        } else {
            "Choose a small region covering your drive. Extracts are limited to 512 MiB."
        });
        let region = self
            .selected_region
            .and_then(|index| self.catalog.get(index));
        if ui
            .add_enabled(
                enabled && region.is_some(),
                egui::Button::new("Download and install"),
            )
            .on_hover_text(
                "Download the selected region and prepare it for offline driving directions.",
            )
            .on_disabled_hover_text("Select a region and make sure online downloads are available.")
            .clicked()
            && let Some(region) = region.cloned()
        {
            self.start(
                ui.ctx(),
                "Starting the road download…",
                true,
                move |cancel, progress| {
                    offline::exclusive(|| {
                        offline::download(&root, region, cancel, progress).map(Outcome::Installed)
                    })
                },
            );
        }
    }
}

#[cfg(test)]
#[test]
fn cache_root_change_discards_pending_road_data() {
    let (sender, receiver) = mpsc::channel();
    let cancel = CancellationToken::new();
    let mut state = RoadData {
        root: Some(PathBuf::from("old-cache")),
        pending: Some(Pending {
            cancel: cancel.clone(),
            receiver,
            status: "Testing",
            cancellable: true,
        }),
        ..Default::default()
    };
    assert!(state.poll(Path::new("new-cache"), false, &egui::Context::default()));
    assert!(cancel.is_canceled());
    assert!(
        sender
            .send(Event::Done(Ok(Outcome::Inspected(None))))
            .is_err()
    );
    assert!(state.available_root().is_none());
}
