//! What the height study can report at each height besides its coverage cells.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui;

use super::links::LinkTotal;
use crate::app::HexCell;
use crate::engine::population::{PopulationManager, PopulationTile};

/// Centers sampled between cancellation checks.
const POPULATION_CHUNK: usize = 4096;

/// The optional additions chosen in the dialog. Covered area is always reported there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Trackers {
    /// Stamp the covered area on every GIF frame.
    pub area_on_frames: bool,
    pub population: bool,
    pub link_count: bool,
    /// Draw the transmitter's links on the impact map or on every GIF frame.
    pub show_links: bool,
}

impl Trackers {
    /// Links are solved only when something displays them, because each height costs a solve.
    pub(super) fn needs_links(self) -> bool {
        self.link_count || self.show_links
    }
}

/// The study's results at one antenna height.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CoverageSample {
    pub height_m: f64,
    pub area_km2: f64,
    /// `None` when not tracked, or when no loaded raster spans any covered cell.
    pub population: Option<PopulationTotal>,
    /// `None` when links were not solved.
    pub links: Option<LinkTotal>,
    /// `None` when the return direction was not computed.
    pub two_way: Option<TwoWaySample>,
}

/// The part of the covered ground that can also answer the transmitter.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TwoWaySample {
    pub area_km2: f64,
    pub population: Option<PopulationTotal>,
}

/// People modeled inside the covered cells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PopulationTotal {
    pub people: f64,
    /// Some covered cells lie outside every loaded raster, so the figure is a lower bound.
    pub partial: bool,
}

/// One cell center's population sample.
#[derive(Clone, Copy, Debug)]
pub(super) struct CellPopulation {
    /// `None` for no data, which a raster also reports for uninhabited ground.
    pub people: Option<f64>,
    pub inside_raster: bool,
}

/// Samples the loaded WorldPop rasters for cells of side `hex_resolution_m`. Worker only.
pub(super) fn raster_lookup(
    tiles: &[Arc<PopulationTile>],
    hex_resolution_m: f64,
) -> impl FnMut(&[(f64, f64)]) -> Vec<CellPopulation> {
    move |centers| {
        PopulationManager::coverage_hex_populations(tiles, centers, hex_resolution_m)
            .into_iter()
            .zip(centers)
            .map(|(people, &(lat, lon))| CellPopulation {
                people,
                inside_raster: tiles.iter().any(|tile| tile.contains(lat, lon)),
            })
            .collect()
    }
}

/// Fills each sample's population from its covered cells (`covered[i]` belongs to `samples[i]`).
///
/// Heights share one grid, so each distinct cell is looked up once. Leaves the samples untouched
/// if `cancel` stops holding 1.
pub(super) fn add_population(
    samples: &mut [CoverageSample],
    covered: &[Vec<&HexCell>],
    cancel: &AtomicU64,
    mut lookup: impl FnMut(&[(f64, f64)]) -> Vec<CellPopulation>,
) {
    let mut index = HashMap::new();
    let mut centers = Vec::new();
    for cell in covered.iter().flatten() {
        if let Some(key) = super::cell_key(cell) {
            index.entry(key).or_insert_with(|| {
                centers.push(cell.center());
                centers.len() - 1
            });
        }
    }
    let mut found = Vec::with_capacity(centers.len());
    for chunk in centers.chunks(POPULATION_CHUNK) {
        if cancel.load(Ordering::Relaxed) != 1 {
            return;
        }
        found.extend(lookup(chunk));
    }
    for (sample, cells) in samples.iter_mut().zip(covered) {
        let mut people = 0.0;
        let mut inside = 0usize;
        for cell in cells {
            let Some(value) = super::cell_key(cell)
                .and_then(|key| index.get(&key))
                .and_then(|&position| found.get(position))
            else {
                continue;
            };
            people += value.people.unwrap_or(0.0);
            inside += usize::from(value.inside_raster);
        }
        sample.population = (cells.is_empty() || inside > 0).then_some(PopulationTotal {
            people,
            partial: inside < cells.len(),
        });
    }
}

/// A population raster being loaded at the user's request from the study dialog.
#[derive(Default)]
pub(super) struct PopulationLoad {
    pending: Option<(&'static str, Receiver<bool>)>,
    pub message: Option<String>,
}

impl PopulationLoad {
    pub(super) fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Loads (downloading if needed) `country`'s raster on a worker.
    pub(super) fn start(
        &mut self,
        country: &'static str,
        manager: &Arc<PopulationManager>,
        ctx: &egui::Context,
    ) {
        let manager = manager.clone();
        let ctx = ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some((country, rx));
        self.message = None;
        std::thread::spawn(move || {
            manager.clear_failed(&format!(
                "worldpop_{}_2020_UNadj_constrained",
                country.to_ascii_lowercase()
            ));
            let _ = tx.send(manager.fetch_tile_for_country(country).is_some());
            ctx.request_repaint();
        });
    }

    pub(super) fn poll(&mut self) {
        let Some((country, rx)) = &self.pending else {
            return;
        };
        let loaded = match rx.try_recv() {
            Ok(loaded) => loaded,
            Err(TryRecvError::Disconnected) => false,
            Err(TryRecvError::Empty) => return,
        };
        self.message = Some(if loaded {
            format!("{country} population data loaded. Calculate again to include it.")
        } else {
            format!(
                "Could not load {country} population data. Check the connection, Work Offline \
                 and population sources, then retry."
            )
        });
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(lon: f64) -> HexCell {
        HexCell {
            polygon: vec![(0.0, lon), (1.0, lon), (1.0, lon + 1.0)],
            color_rgba: (0, 0, 0, 150),
            snr_db: 1.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn population_sums_each_height_and_samples_shared_cells_once() {
        let (a, b) = (cell(0.0), cell(2.0));
        let covered = vec![vec![&a], vec![&a, &b], vec![]];
        let mut samples = [CoverageSample::default(); 3];
        let mut looked_up = 0;
        add_population(&mut samples, &covered, &AtomicU64::new(1), |centers| {
            looked_up += centers.len();
            centers
                .iter()
                .map(|_| CellPopulation {
                    people: Some(10.0),
                    inside_raster: true,
                })
                .collect()
        });
        assert_eq!(looked_up, 2);
        let people: Vec<_> = samples
            .iter()
            .map(|sample| sample.population.map(|total| total.people))
            .collect();
        assert_eq!(people, vec![Some(10.0), Some(20.0), Some(0.0)]);
        assert!(
            samples
                .iter()
                .all(|sample| !sample.population.unwrap().partial)
        );
    }

    #[test]
    fn population_outside_every_raster_is_partial_or_unavailable_not_zero() {
        let (inside, outside) = (cell(0.0), cell(2.0));
        let outside_center = outside.center();
        let covered = vec![vec![&inside, &outside], vec![&outside]];
        let mut samples = [CoverageSample::default(); 2];
        add_population(&mut samples, &covered, &AtomicU64::new(1), |centers| {
            centers
                .iter()
                .map(|&center| {
                    let inside_raster = center != outside_center;
                    CellPopulation {
                        people: inside_raster.then_some(5.0),
                        inside_raster,
                    }
                })
                .collect()
        });
        assert_eq!(
            samples[0].population,
            Some(PopulationTotal {
                people: 5.0,
                partial: true
            })
        );
        assert_eq!(samples[1].population, None);
    }

    #[test]
    fn canceled_population_leaves_samples_untracked() {
        let a = cell(0.0);
        let mut samples = [CoverageSample::default()];
        add_population(&mut samples, &[vec![&a]], &AtomicU64::new(0), |_| {
            panic!("a canceled study must not read rasters")
        });
        assert!(samples[0].population.is_none());
    }
}
