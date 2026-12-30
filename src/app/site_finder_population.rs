//! Population readiness and explicit background loading for candidate scans.

use std::sync::{Arc, mpsc};

use eframe::egui;

use crate::engine::{population::PopulationManager, terrain::RasterBounds};
pub use crate::site_finder_population::{Readiness, evaluation_bounds, readiness};

/// Site Finder's population-data panel state: the country code being edited and
/// the single background load, whose reply is a user-facing message.
pub(crate) struct PopulationUi {
    country: String,
    pending: Option<mpsc::Receiver<String>>,
    message: Option<String>,
}

impl Default for PopulationUi {
    fn default() -> Self {
        Self {
            country: "USA".into(),
            pending: None,
            message: None,
        }
    }
}

/// Normalizes a three-letter ISO country code to upper case. Anything else is
/// rejected, which also keeps the value safe to embed in a cache file name.
fn country_code(input: &str) -> Option<String> {
    let code = input.trim();
    (code.len() == 3 && code.bytes().all(|c| c.is_ascii_alphabetic()))
        .then(|| code.to_ascii_uppercase())
}

impl PopulationUi {
    pub(crate) fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn set_country(&mut self, country: &str) {
        if let Some(code) = country_code(country) {
            self.country = code;
        }
    }

    /// Collects the load result. A worker that died is reported as retryable so
    /// scanning is never left blocked on a load that will not finish.
    pub(crate) fn poll(&mut self) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(message) => {
                    self.message = Some(message);
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.message = Some("Population load stopped. You can retry.".into());
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    /// Draws the readiness line and loader. `bounds` is the search area plus
    /// range, or `None` before the map has reported its size. The country
    /// defaults to USA and switches to the one at the area's center, but only
    /// while still USA so a manual choice is not overridden. Loading runs on a
    /// worker; this only polls it.
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        manager: &Arc<PopulationManager>,
        bounds: Option<RasterBounds>,
    ) {
        self.poll();
        if let Some(ref bounds) = bounds
            && self.country == "USA"
        {
            let mid_lat = (bounds.south + bounds.north) / 2.0;
            let mid_lon = (bounds.west + bounds.east) / 2.0;
            if let Some(detected) =
                crate::engine::population::country_code_for_point(mid_lat, mid_lon)
                && detected != "USA"
            {
                self.country = detected.to_string();
            }
        }
        let loading = self.is_loading() || manager.is_loading_data();
        if loading {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label("Population data: downloading / loading…");
            });
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        } else if let Some(bounds) = bounds {
            let rasters = manager.loaded_raster_bounds();
            ui.label(match readiness(&bounds, &rasters) {
                Readiness::Missing => "Population data: missing for this search area and range",
                Readiness::Partial => {
                    "Population data: partially available — load all relevant countries"
                }
                Readiness::Ready => {
                    "Population data: ready — loaded raster spans the search area and range"
                }
            });
            if !rasters.is_empty() {
                let countries: Vec<_> = rasters
                    .iter()
                    .map(|(country, _)| country.as_str())
                    .collect();
                ui.small(format!("Loaded: {}", countries.join(", ")));
            }
        } else {
            ui.label("Population data: waiting for map bounds");
        }
        ui.small("Availability checks raster extents; pixels outside a country or with no data still contribute zero.");
        ui.horizontal_wrapped(|ui| {
            ui.label("Country code:");
            ui.add(egui::TextEdit::singleline(&mut self.country).desired_width(55.0).char_limit(3))
                .on_hover_text("Three-letter country code, for example USA, CAN, or AUS. Load each country needed by the scan.");
            let code = country_code(&self.country);
            if ui.add_enabled(!loading && code.is_some(), egui::Button::new("Load / Retry Population Data"))
                .on_hover_text("Load this country's cached WorldPop raster or download it from the configured population sources. Runs in the background; retries failed or canceled loads.")
                .on_disabled_hover_text("Enter a three-letter country code and wait for any current population load to finish.")
                .clicked()
                && let Some(code) = code
            {
                let manager = manager.clone();
                let ctx = ui.ctx().clone();
                let (tx, rx) = mpsc::channel();
                self.pending = Some(rx);
                self.message = None;
                std::thread::spawn(move || {
                    manager.clear_failed(&format!("worldpop_{}_2020_UNadj_constrained", code.to_ascii_lowercase()));
                    let message = if manager.fetch_tile_for_country(&code).is_some() {
                        format!("{code} population data loaded. Run a new scan to use it.")
                    } else {
                        format!("Could not load {code} population data. Check the country code, connection, and population sources, then retry.")
                    };
                    let _ = tx.send(message);
                    ctx.request_repaint();
                });
            }
        });
        if let Some(message) = &self.message {
            ui.label(message);
        }
        ui.small("After loading data, run a new scan. Existing candidate scores are not recalculated automatically.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn country_codes_are_normalized_and_cannot_be_paths() {
        assert_eq!(country_code(" aus ").as_deref(), Some("AUS"));
        for invalid in ["", "US", "USA1", "../", "A/U", "ééé"] {
            assert_eq!(country_code(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn completed_or_disconnected_loads_do_not_leave_scanning_blocked() {
        let (sender, receiver) = mpsc::channel();
        let mut state = PopulationUi {
            pending: Some(receiver),
            ..Default::default()
        };
        state.poll();
        assert!(state.is_loading());
        sender.send("Loaded".into()).unwrap();
        state.poll();
        assert!(!state.is_loading());
        assert_eq!(state.message.as_deref(), Some("Loaded"));

        let (sender, receiver) = mpsc::channel();
        state.pending = Some(receiver);
        drop(sender);
        state.poll();
        assert!(!state.is_loading());
        assert!(state.message.is_some());
    }
}
