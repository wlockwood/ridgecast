//! Manual Overpass acquisition and preview for the current network session.
use super::*;
use crate::engine::{
    buildings::{self, Area, Mode, Surface},
    download_tracker as dl,
};
use std::path::Path;

pub(super) struct Layer {
    data: Arc<Surface>,
    texture: egui::TextureHandle,
    cached: bool,
}
pub(super) struct Buildings {
    endpoint: String,
    half_width: f64,
    layer: Option<Layer>,
    enabled: bool,
    paint: bool,
}
impl Default for Buildings {
    fn default() -> Self {
        Self {
            endpoint: buildings::DEFAULT_ENDPOINT.into(),
            half_width: 500.,
            layer: None,
            enabled: false,
            paint: true,
        }
    }
}
impl State {
    pub(crate) fn point_buildings(&self) -> Option<Arc<Surface>> {
        self.buildings
            .layer
            .as_ref()
            .filter(|_| self.buildings.enabled)
            .map(|l| l.data.clone())
    }
    /// Drops the estimated-roof layer and stops any load in flight, so leaving
    /// Experimental mode cannot leave it silently shaping results.
    pub(crate) fn close_experimental(&mut self) {
        if self.buildings.layer.is_some() || self.job.is_some() {
            self.cancel();
            self.buildings.layer = None;
            self.buildings.enabled = false;
            self.result = None;
        }
    }
    pub(super) fn accept_layer(&mut self, layer: Layer) -> String {
        let source = if layer.cached {
            "Loaded from disk"
        } else {
            "Downloaded and cached"
        };
        self.buildings.layer = Some(layer);
        self.buildings.enabled = true;
        self.buildings.paint = true;
        self.result = None;
        format!("{source}. Recalculate the viewshed or refresh the profile.")
    }
    pub(super) fn building_controls(
        &mut self,
        ui: &mut egui::Ui,
        observer: GeoPoint,
        root: &Path,
        busy: bool,
    ) {
        let before = self.point_buildings();
        let request = ui.collapsing("OpenStreetMap buildings (experimental)", |ui| {
            self.buildings.controls(ui, observer, busy)
        });
        request.header_response.on_hover_text("Add estimated roof heights to this viewshed and refreshed link profiles where measured heights are unavailable.");
        if before != self.point_buildings() {
            self.result = None;
            self.status = "Building inputs changed. Recalculate or refresh the profile.".into();
        }
        if let Some(layer) = &self.buildings.layer {
            let [height, levels, default] = layer.data.counts;
            let [s, w, n, e] = layer.data.area.bounds();
            ui.small(format!("© OpenStreetMap contributors · ODbL · {height} heights, {levels} level estimates, {default} defaults, {} skipped",layer.data.skipped));
            ui.small(format!("Loaded area {s:.5}°, {w:.5}° to {n:.5}°, {e:.5}°"));
            if self.buildings.enabled {
                ui.label("Active in viewshed and refreshed Link Profile only. Network links and coverage stay unchanged.");
            }
        }
        let Some((area, mode)) = request.body_returned.flatten() else {
            return;
        };
        let cache = root.to_path_buf();
        let url = self.buildings.endpoint.clone();
        let textures = ui.ctx().clone();
        let generation = dl::cancel_all_generation();
        self.status = "Loading building footprints…".into();
        self.start(ui.ctx(), move |cancel| {
            let (surface, cached) = dl::with_download_generation(generation, || {
                buildings::load(&cache, &url, area, mode, cancel)
            })?;
            let mut pixels = Vec::with_capacity(surface.cells().len());
            for row in surface.cells().chunks(buildings::SIDE) {
                if cancel.load(Ordering::Acquire) {
                    return Err("Canceled.".into());
                }
                pixels.extend(row.iter().map(|&height| {
                    if height > 0. {
                        egui::Color32::from_rgba_unmultiplied(
                            236,
                            135,
                            32,
                            (90. + height * 4.).min(235.) as u8,
                        )
                    } else {
                        egui::Color32::TRANSPARENT
                    }
                }));
            }
            let image = egui::ColorImage::new([buildings::SIDE; 2], pixels);
            let texture =
                textures.load_texture("OSM footprints", image, egui::TextureOptions::NEAREST);
            Ok(Reply::Buildings(Layer {
                data: Arc::new(surface),
                texture,
                cached,
            }))
        });
    }
}
impl Buildings {
    pub(super) fn paint(&self, ui: &egui::Ui, projector: &walkers::Projector) {
        let Some(layer) = &self.layer else { return };
        if !self.paint {
            return;
        }
        let [south, west, north, east] = layer.data.area.bounds();
        let project = |lon, lat| {
            projector
                .project(walkers::Position::new(lon, lat))
                .to_pos2()
        };
        // Tiny non-wrapping boxes. Split into strips for Mercator latitude.
        for i in 0..8 {
            let bottom = i as f64 / 8.;
            let top = (i + 1) as f64 / 8.;
            let lat = |f| north + (south - north) * f;
            let rect =
                egui::Rect::from_min_max(project(west, lat(bottom)), project(east, lat(top)));
            if rect.is_positive() && ui.is_rect_visible(rect) {
                ui.painter().image(
                    layer.texture.id(),
                    rect,
                    egui::Rect::from_min_max(
                        egui::pos2(0., bottom as f32),
                        egui::pos2(1., top as f32),
                    ),
                    egui::Color32::WHITE,
                );
            }
        }
    }
    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        observer: GeoPoint,
        busy: bool,
    ) -> Option<(Area, Mode)> {
        if busy {
            ui.small("Wait for the current job before changing buildings.");
            return None;
        }
        ui.small("Fetch sends the bounding box and your IP address to the chosen provider. Use cache only for private or offline planning. Public Overpass servers are shared.");
        ui.horizontal(|ui|{
            ui.label("Overpass endpoint");
            ui.add(egui::TextEdit::singleline(&mut self.endpoint).char_limit(1024)).on_hover_text("Use a trusted HTTPS Overpass interpreter. No credentials, query or redirects. This address lasts for the session.");
        });
        ui.add(egui::DragValue::new(&mut self.half_width).speed(5.).range(100.0..=1000.).prefix("Half-width ").suffix(" m"))
            .on_hover_text("The request is a square around the observer, up to about 4 km². Smaller areas give smaller cells.");
        let mut action = None;
        match Area::around(observer.lat, observer.lon, self.half_width) {
            Err(e) => {
                ui.label(e);
            }
            Ok(area) => {
                let [s, w, n, e] = area.bounds();
                ui.label(format!("Request S/W/N/E · {s:.6}, {w:.6}, {n:.6}, {e:.6}"));
                let online = dl::control_state() != dl::DownloadControlState::Offline;
                ui.horizontal_wrapped(|ui|{
                    for (mode,name,hint) in [
                        (Mode::CachedOnly,"Cache only","Read this exact box and provider on disk. No request."),
                        (Mode::FetchMissing,"Fetch if missing","Use cached data first. On a miss send one query to the displayed provider and cache a valid response."),
                        (Mode::Refresh,"Refresh buildings","Send the displayed box even when cached. Replace a cache entry only after validation."),
                    ]{
                        if ui.add_enabled(online||mode==Mode::CachedOnly,egui::Button::new(name)).on_hover_text(hint).on_disabled_hover_text("Work Offline prevents sending this request. Use Cache only.").clicked(){action=Some((area,mode));}
                    }
                });
            }
        }
        if self.layer.is_some() {
            ui.checkbox(&mut self.enabled,"Use estimated building heights").on_hover_text("Use this session layer in the next viewshed and refreshed point profile. Measured LiDAR takes priority. Clear this to remove the fallback.");
            ui.checkbox(&mut self.paint,"Show orange footprint preview").on_hover_text("Show the raw raster on the 2D map while this window is open. Darker orange indicates taller buildings, including where measured data take priority.");
            if ui.button("Unload buildings").on_hover_text("Remove this session layer and the viewshed result. The source response stays in the bounded disk cache.").clicked(){
                self.layer=None;
                self.enabled=false;
            }
        }
        action
    }
}
