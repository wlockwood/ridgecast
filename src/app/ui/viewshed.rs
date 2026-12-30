//! Transient viewshed state. Each computation owns its terrain/cache readers.
//! Exports operate on the last accepted grid, never on changed controls.
use super::file_dialog;
use crate::{
    analysis::viewshed::{Format, Options, Sources, Viewshed, Visibility},
    app::RidgeCastApp,
    engine::terrain::GeoPoint,
    graph::routing::NodeListIdentity,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

mod footprints;
mod panorama;

struct Display {
    data: Arc<Viewshed>,
    texture: egui::TextureHandle,
    nodes: NodeListIdentity,
    catalog: u64,
}

enum Reply {
    Buildings(footprints::Layer),
    Ready(Box<Display>),
    Saved(String),
}

struct Job {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Reply, String>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct State {
    buildings: footprints::Buildings,
    open: bool,
    draft: Option<Options>,
    result: Option<Box<Display>>,
    job: Option<Job>,
    show_overlay: bool,
    picker: Option<(egui::Id, Format)>,
    status: String,
    generation: u64,
}

impl State {
    pub(crate) fn open_at(&mut self, point: GeoPoint) {
        let mut options = self.draft.unwrap_or_else(|| Options::at(point));
        if options.observer != point {
            self.cancel();
            self.result = None;
            self.status.clear();
            options.observer = point;
        }
        self.draft = Some(options);
        self.open = true;
        self.show_overlay = true;
    }

    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(&AtomicBool) -> Result<Reply, String> + Send + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        match std::thread::Builder::new()
            .name("viewshed".into())
            .spawn(move || {
                let _ = tx.send(work(&flag));
                ctx.request_repaint();
            }) {
            Ok(_) => self.job = Some(Job { rx, cancel }),
            Err(e) => self.status = format!("Could not start the worker. {e}"),
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((id, format)) = self.picker
            && let Some(choice) = file_dialog::take(ctx, id)
        {
            self.picker = None;
            if self.open
                && let (Some(path), Some(display)) = (choice, &self.result)
            {
                let data = display.data.clone();
                self.start(ctx, move |cancel| {
                    data.export(&path, format, cancel)?;
                    Ok(Reply::Saved(format!("Saved {}", path.display())))
                });
            }
        }
        let Some(job) = &self.job else { return };
        let reply = match job.rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Viewshed worker stopped.".into()),
            Ok(reply) => reply,
        };
        let canceled = job.cancel.load(Ordering::Acquire);
        self.job = None;
        self.status = match reply {
            Ok(Reply::Saved(message)) => message,
            _ if canceled => "Canceled.".into(),
            Ok(Reply::Buildings(layer)) => self.accept_layer(layer),
            Ok(Reply::Ready(display)) => {
                self.result = Some(display);
                self.generation = self.generation.wrapping_add(1);
                self.show_overlay = true;
                String::new()
            }
            Err(message) => message,
        };
    }

    pub(crate) fn paint(&self, ui: &egui::Ui, projector: &walkers::Projector, rect: egui::Rect) {
        if self.open {
            self.buildings.paint(ui, projector);
        }
        if !self.open || !self.show_overlay {
            return;
        }
        let Some(display) = &self.result else { return };
        let grid = display.data.grid;
        // Rows are geographic. Split vertically so Mercator's non-linear scale
        // stays aligned with map features, including at high latitudes.
        let mut mesh = egui::Mesh::with_texture(display.texture.id());
        for shift in [-360., 0., 360.] {
            let project = |lon, lat| {
                projector
                    .project(walkers::Position::new(lon + shift, lat))
                    .to_pos2()
            };
            let bounds = egui::Rect::from_min_max(
                project(grid.west, grid.north),
                project(grid.east(), grid.south()),
            );
            if !bounds.intersects(rect) {
                continue;
            }
            for i in 0..32 {
                let y0 = i as f64 / 32.;
                let y1 = (i + 1) as f64 / 32.;
                let lat = |v: f64| grid.north + (grid.south() - grid.north) * v;
                let band = egui::Rect::from_min_max(
                    project(grid.west, lat(y0)),
                    project(grid.east(), lat(y1)),
                );
                mesh.add_rect_with_uv(
                    band,
                    egui::Rect::from_min_max(egui::pos2(0., y0 as f32), egui::pos2(1., y1 as f32)),
                    egui::Color32::WHITE,
                );
            }
            let origin = display.data.options.observer;
            ui.painter().circle(
                project(origin.lon, origin.lat),
                5.,
                egui::Color32::YELLOW,
                (2., egui::Color32::BLACK),
            );
        }
        ui.painter().add(mesh);
    }
}

impl RidgeCastApp {
    fn compute_viewshed(&mut self, ctx: &egui::Context, options: Options) {
        let terrain = self.terrain_manager.clone();
        let land = self.land_cover_manager.clone();
        let clutter = self.land_cover_config.clone();
        let mut propagation = self.radio_settings.propagation_settings.clone();
        propagation.point_buildings = self.viewshed.point_buildings();
        let network = self.mesh.graph_edit_snapshot();
        let nodes = network.node_list_identity();
        let markers = self.amateur.render_markers();
        let catalog = self.amateur.query_revision();
        let gpu = self
            .gpu_engine
            .clone()
            .filter(|_| self.use_gpu_acceleration);
        let textures = ctx.clone();
        self.viewshed.status.clear();
        self.viewshed.result = None;
        self.viewshed.start(ctx, move |cancel| {
            let sources = Sources {
                terrain: &terrain,
                land: &land,
                clutter: &clutter,
                propagation: &propagation,
                network: &network,
                catalog: &markers,
            };
            let data = Arc::new(sources.compute_accelerated(options, cancel, gpu.as_deref())?);
            let pixels = data
                .cells
                .iter()
                .map(|cell| {
                    let [r, g, b, a] = cell.rgba();
                    egui::Color32::from_rgba_unmultiplied(r, g, b, a)
                })
                .collect();
            if cancel.load(Ordering::Acquire) {
                return Err("Canceled.".into());
            }
            let image = egui::ColorImage::new([data.grid.side; 2], pixels);
            let texture = textures.load_texture("viewshed", image, egui::TextureOptions::NEAREST);
            Ok(Reply::Ready(Box::new(Display {
                data,
                texture,
                nodes,
                catalog,
            })))
        });
    }

    pub(crate) fn show_viewshed(&mut self, ui: &mut egui::Ui) {
        let experimental = self.experimental_enabled();
        let state = &mut self.viewshed;
        state.poll(ui.ctx());
        if !state.open {
            return;
        }
        let Some(mut draft) = state.draft else { return };
        let mut open = true;
        let mut run = false;
        let mut save = None;
        let busy = state.job.is_some() || state.picker.is_some();
        let units = self.unit_system;
        egui::Window::new("Viewshed and horizon").open(&mut open).default_width(625.).vscroll(true).show(ui.ctx(), |ui| {
            ui.label(format!("Observer {:.6}°, {:.6}°", draft.observer.lat, draft.observer.lon))
                .on_hover_text("Right-click a different point on the map to move the observer.");
            settings(ui, &mut draft, units);
            if experimental {
                state.building_controls(ui,draft.observer,&self.active_cache_root,busy);
            }
            let busy=busy||state.job.is_some();
            ui.horizontal_wrapped(|ui| {
                let wait = "Wait for the current operation to finish.";
                run = ui
                    .add_enabled(!busy, egui::Button::new("Calculate viewshed"))
                    .on_hover_text("Trace sightlines in cached terrain around the observer. Missing elevations stay unknown. This makes no downloads.")
                    .on_disabled_hover_text(wait)
                    .clicked();
                if state.job.is_some() {
                    ui.spinner().on_hover_text("The viewshed worker is running.");
                    if ui.button("Cancel").on_hover_text("Stop the current calculation or export before publishing its result.").clicked() {
                        state.cancel();
                    }
                }
                if let Some(message) = (!state.status.is_empty()).then_some(&state.status) {
                    ui.label(message);
                }
            });
            let Some(display) = &state.result else { return };
            let data = &display.data;
            if draft != data.options || display.nodes != self.mesh.node_list_identity() || display.catalog != self.amateur.query_revision() {
                ui.colored_label(ui.visuals().warn_fg_color, "Previous result. Recalculate to include changes.");
            }
            let evidence = &data.evidence;
            let grid = data.grid;
            ui.label(format!("{} × {} cells · {} spacing · ground at observer {}", grid.side, grid.side, units.distance(grid.step_m), units.height(data.observer_ground_m)));
            if data.options.lidar || data.options.land_cover || evidence.building_cells>0 {
                ui.label(format!(
                    "Measured {} · OSM {} · land cover {} · ground only {}",
                    evidence.lidar_cells,evidence.building_cells,
                    evidence.clutter_cells,
                    evidence.ground_cells.saturating_sub(evidence.lidar_cells + evidence.clutter_cells + evidence.building_cells)
                ))
                .on_hover_text("Sample counts include the full square grid. Gaps in optional obstruction data use bare ground. Missing ground leaves visibility unknown.");
            }
            if evidence.pending {
                ui.colored_label(ui.visuals().warn_fg_color, "Some cached terrain was still loading. Recalculate when it is ready.");
            }
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut state.show_overlay, "Show on 2D map").on_hover_text("Show or hide the last calculated grid. Close this window to remove it from the map.");
                for (class, label) in [(Visibility::Visible, "Visible"), (Visibility::Hidden, "Hidden"), (Visibility::Unknown, "Unknown")] {
                    let [r, g, b, _] = class.rgba();
                    ui.colored_label(egui::Color32::from_rgb(r, g, b), format!("■ {label}"));
                }
                for (format, name, hint) in [
                    (Format::GeoTiff, "GeoTIFF…", "Save the last grid in geographic coordinates. Values are 0 outside, 1 unknown, 2 hidden and 3 visible."),
                    (Format::Png, "PNG…", "Save the last color grid with transparency, without map imagery or geographic tags."),
                ] {
                    if ui.add_enabled(!busy, egui::Button::new(name)).on_hover_text(hint).on_disabled_hover_text("Finish the current operation before exporting.").clicked() {
                        save = Some(format);
                    }
                }
            });
            panorama::show(ui, data, state.generation, units);
        });
        state.draft = Some(draft);
        state.open = open;
        if !open {
            state.cancel();
            return;
        }
        if let Some(format) = save {
            let id = egui::Id::new((
                "viewshed-export",
                self.network_document.epoch,
                state.generation,
            ));
            if file_dialog::request(ui.ctx(), id, move || {
                let (kind, ext) = match format {
                    Format::GeoTiff => ("GeoTIFF", "tif"),
                    Format::Png => ("PNG", "png"),
                };
                rfd::FileDialog::new()
                    .add_filter(kind, &[ext])
                    .set_file_name(format!("viewshed.{ext}"))
                    .save_file()
            }) {
                state.picker = Some((id, format));
            } else {
                state.status = "Could not open the file dialog.".into();
            }
        }
        if run {
            self.compute_viewshed(ui.ctx(), draft);
        }
    }
}

fn settings(ui: &mut egui::Ui, draft: &mut Options, units: crate::app::units::UnitSystem) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Observer");
        units.height_drag(ui, &mut draft.observer_m, 0.0..=10_000., "").on_hover_text("Eye or antenna height above bare ground at the selected point.");
        ui.label("Target");
        units
            .height_drag(ui, &mut draft.target_m, 0.0..=10_000., "")
            .on_hover_text("Height above ground to test at each cell and at FCC locations. Network labels use each radio’s own antenna height.");
        ui.label("Radius");
        units
            .distance_drag(ui, &mut draft.radius_m, 100.0..=50_000., "")
            .on_hover_text("Maximum distance from the observer. Increasing it also makes cells larger.");
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Grid");
        for radius in [64, 128, 256] {
            let side = radius * 2 + 1;
            ui.radio_value(&mut draft.radius_cells, radius, format!("{side} × {side}"))
                .on_hover_text(format!("About {} per cell. Finer grids can resolve narrower ridges but take longer.", units.distance(draft.radius_m / radius as f64)));
        }
        let mut curved = draft.k.is_some();
        if ui.checkbox(&mut curved, "Earth curvature").on_hover_text("Include the drop below the local horizon. Turn off for a flat-Earth comparison.").changed() {
            draft.k = curved.then_some(4. / 3.);
        }
        if let Some(k) = &mut draft.k {
            ui.add(egui::DragValue::new(k).prefix("k ").speed(0.01).range(0.25..=10.0))
                .on_hover_text("Effective Earth radius multiplier. 1 gives geometric curvature and 1.333 approximates standard radio refraction.");
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut draft.lidar, "Cached LiDAR")
            .on_hover_text("Raise intervening terrain by measured obstruction heights where available. Gaps use active OSM buildings, then optional land cover and bare ground.");
        ui.checkbox(&mut draft.land_cover, "Land-cover clutter")
            .on_hover_text("Apply configured class heights between endpoints where selected LiDAR is missing. This switch only affects this viewshed.");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::viewshed::{Evidence, Grid, Label};
    use crate::app::{test_frame::RunTestFrame, units::UnitSystem};

    #[test]
    fn moving_observer_cancels_the_old_job_and_discards_a_late_reply() {
        let mut state = State::default();
        state.open_at(GeoPoint { lat: 0., lon: 1. });
        let (tx, rx) = mpsc::sync_channel(1);
        let flag = Arc::new(AtomicBool::new(false));
        state.job = Some(Job {
            rx,
            cancel: flag.clone(),
        });
        state.open_at(GeoPoint { lat: 0., lon: 2. });
        assert!(flag.load(Ordering::Acquire));
        tx.send(Err("previous failure".into())).unwrap();
        state.poll(&egui::Context::default());
        assert!(state.job.is_none());
        assert_eq!(state.status, "Canceled.");
        assert_eq!(state.draft.unwrap().observer.lon, 2.);
    }

    #[test]
    fn panorama_renders_gaps_and_both_label_sources_in_a_frame() {
        let mut draft = Options::at(GeoPoint {
            lat: 46.,
            lon: -122.,
        });
        let data = Viewshed {
            grid: Grid {
                side: 33,
                step_m: 10.,
                west: -122.,
                north: 46.,
                dlon: 0.001,
                dlat: 0.001,
            },
            options: draft,
            cells: vec![Visibility::Visible; 33 * 33],
            horizon_deg: vec![Some(0.2), None, Some(-1.), Some(0.)],
            labels: [false, true]
                .into_iter()
                .map(|catalog| Label {
                    name: if catalog { "ABC" } else { "Hill" }.to_string(),
                    catalog,
                    bearing_deg: if catalog { 180. } else { 45. },
                    angle_deg: 0.4,
                    distance_m: 100.,
                })
                .collect(),
            observer_ground_m: 0.,
            evidence: Evidence::default(),
        };
        let ctx = egui::Context::default();
        let output = ctx.run_test_frame(Default::default(), |ui| {
            settings(ui, &mut draft, UnitSystem::Metric);
            panorama::show(ui, &data, 1, UnitSystem::Metric);
        });
        assert!(!output.shapes.is_empty());
        assert_eq!(draft, data.options);
    }
}
