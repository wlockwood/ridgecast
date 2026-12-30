//! Background Site Finder scores that drive the Network list's "site score"
//! sorts. Scores are computed per site on a worker, reused until their inputs
//! change or a new RF solve completes, and handed to the sorter as a snapshot.
use super::RidgeCastApp;
use crate::graph::models::{NodeId, NodeType};
use eframe::egui;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, mpsc};

/// `(mode_is_population, site, input signature, score)` from the scoring worker.
type ScoreMessage = (bool, NodeId, u64, f32);

/// Cached Site Finder score per node for both Area and Population sort modes.
/// Both buckets stay resident across toggles so switching between them updates
/// instantaneously when settings and node inputs have not changed.
#[derive(Default)]
pub(crate) struct NodeSortScores {
    /// Which metric `snapshot` currently represents (`true` = population).
    population: Option<bool>,
    area_settings: Option<u64>,
    population_settings: Option<u64>,
    topology: Option<u64>,
    /// Signature of each site's scoring inputs at the last topology change.
    signatures: HashMap<NodeId, u64>,
    area_entries: HashMap<NodeId, (u64, f32)>,
    population_entries: HashMap<NodeId, (u64, f32)>,
    active_worker_population: Option<bool>,
    needs_scan: bool,
    snapshot: Arc<HashMap<NodeId, f32>>,
    revision: u64,
    rx: Option<mpsc::Receiver<ScoreMessage>>,
}

impl NodeSortScores {
    fn entries(&self, population: bool) -> &HashMap<NodeId, (u64, f32)> {
        if population {
            &self.population_entries
        } else {
            &self.area_entries
        }
    }

    fn entries_mut(&mut self, population: bool) -> &mut HashMap<NodeId, (u64, f32)> {
        if population {
            &mut self.population_entries
        } else {
            &mut self.area_entries
        }
    }

    /// Score snapshot and its generation, for the list sorter's cache key.
    pub(crate) fn snapshot(&self) -> (&Arc<HashMap<NodeId, f32>>, u64) {
        (&self.snapshot, self.revision)
    }

    /// True while some sites are still waiting for a score.
    pub(crate) fn is_pending(&self) -> bool {
        self.rx.is_some() || self.needs_scan
    }

    /// Drops scores and in-flight results from before a completed RF solve.
    pub(crate) fn invalidate(&mut self) {
        self.rx = None;
        self.active_worker_population = None;
        self.area_entries.clear();
        self.population_entries.clear();
        self.area_settings = None;
        self.population_settings = None;
        self.topology = None;
        self.needs_scan = true;
        if !self.snapshot.is_empty() {
            self.publish();
        }
    }

    /// Rebuilds the sorter-facing snapshot from the active mode's entries.
    fn publish(&mut self) {
        let entries = self.entries(self.population.unwrap_or(false));
        self.snapshot = Arc::new(entries.iter().map(|(id, e)| (*id, e.1)).collect());
        self.revision = self.revision.wrapping_add(1);
    }
}

/// Hashes whatever `values` feeds in. Used for change detection only, never persisted.
fn hash_of(values: impl FnOnce(&mut std::collections::hash_map::DefaultHasher)) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    values(&mut hasher);
    hasher.finish()
}

impl RidgeCastApp {
    /// Keeps `node_sort_scores` current for the active sort mode. Cheap when
    /// nothing changed; all scoring runs on a worker thread.
    pub(crate) fn update_node_sort_scores(&mut self, ctx: &egui::Context) {
        let Some(population) = self.node_sort_mode.site_score_population() else {
            // Leaving a score sort cancels any outstanding scoring while keeping
            // already computed area and population buckets resident.
            self.graph_display.node_sort_scores.rx = None;
            self.graph_display.node_sort_scores.active_worker_population = None;
            return;
        };

        let range = self.coverage_settings.range_m;
        let settings = self.node_site_score_settings_hash(population);
        let topology = self.mesh.topology_revision();

        let state = &mut self.graph_display.node_sort_scores;
        let mut changed = false;
        if state.population != Some(population) {
            state.population = Some(population);
            if state.active_worker_population != Some(population) {
                state.rx = None;
                state.active_worker_population = None;
            }
            state.needs_scan = true;
            changed = true;
        }
        let mode_settings = if population {
            &mut state.population_settings
        } else {
            &mut state.area_settings
        };
        if *mode_settings != Some(settings) {
            *mode_settings = Some(settings);
            state.entries_mut(population).clear();
            if state.active_worker_population == Some(population) {
                state.rx = None;
                state.active_worker_population = None;
            }
            state.needs_scan = true;
            changed = true;
        }
        if state.topology != Some(topology) {
            state.topology = Some(topology);
            state.signatures.clear();
            for node in self.mesh.nodes() {
                if node.node_type == NodeType::Marker {
                    continue;
                }
                if let Some(sys) = self.mesh.resolve_node(node.id) {
                    let signature = hash_of(|h| {
                        // Bit patterns, since f64 is not `Hash`.
                        sys.lat.to_bits().hash(h);
                        sys.lon.to_bits().hash(h);
                        sys.antenna_height_agl.to_bits().hash(h);
                        sys.prediction_dbm().to_bits().hash(h);
                        sys.antenna_gain_dbi.to_bits().hash(h);
                        sys.system_loss_db.to_bits().hash(h);
                        sys.coverage_range_m.map(f64::to_bits).hash(h);
                    });
                    state.signatures.insert(node.id, signature);
                }
            }
            state
                .area_entries
                .retain(|id, (sig, _)| state.signatures.get(id) == Some(sig));
            state
                .population_entries
                .retain(|id, (sig, _)| state.signatures.get(id) == Some(sig));
            state.needs_scan = true;
            changed = true;
        }

        if let Some(rx) = state.rx.take() {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok((msg_pop, id, signature, score)) => {
                        state.entries_mut(msg_pop).insert(id, (signature, score));
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        // Publish once per finished batch so the list is not
                        // re-sorted for every single score.
                        state.active_worker_population = None;
                        state.needs_scan = true;
                        changed = true;
                        disconnected = true;
                        break;
                    }
                }
            }
            if !disconnected {
                state.rx = Some(rx);
            }
        }

        if state.rx.is_none() && state.needs_scan {
            state.needs_scan = false;
            let active_entries = state.entries(population);
            let missing: Vec<NodeId> = state
                .signatures
                .iter()
                .filter(|(id, signature)| active_entries.get(id).map(|e| e.0) != Some(**signature))
                .map(|(id, _)| *id)
                .collect();
            if !missing.is_empty() {
                let jobs: Vec<_> = missing
                    .into_iter()
                    .filter_map(|id| {
                        let signature = state.signatures[&id];
                        self.mesh.resolve_node(id).map(|sys| (id, signature, sys))
                    })
                    .collect();
                let (tx, rx) = mpsc::channel();
                self.graph_display.node_sort_scores.rx = Some(rx);
                self.graph_display.node_sort_scores.active_worker_population = Some(population);
                let terrain = self.terrain_manager.clone();
                let freq = self.mesh.frequency_mhz;
                let pop_mgr = population.then(|| self.population_manager.clone());
                let water_weight = self.site_settings.water_weight as f64;
                let coastline_attenuation = self.site_settings.coastline_attenuation;
                let coastline_falloff_m =
                    self.site_settings.water_coastline_distance_km as f64 * 1000.0;
                let noise_model = self.site_finder_noise_model();
                let gpu_opt = if crate::engine::propagation::active_model().coverage_model()
                    == crate::engine::propagation::PropagationModel::ItmLongleyRice
                {
                    self.gpu_engine.clone()
                } else {
                    None
                };
                let ctx = ctx.clone();
                // Scores are per site in isolation (no existing-coverage filter), at
                // the Site Finder's default 20/10/0 dB good/fair/marginal SNR bands
                // and a 2 m receive height.
                std::thread::spawn(move || {
                    for (id, signature, sys) in jobs {
                        let breakdown =
                            crate::engine::site_finder::evaluate_site_score_gpu_or_cpu_with_options(
                                sys.lat,
                                sys.lon,
                                sys.coverage_range_m.unwrap_or(range),
                                freq,
                                &terrain,
                                gpu_opt.as_deref(),
                                sys.antenna_height_agl,
                                2.0,
                                sys.prediction_dbm(),
                                sys.antenna_gain_dbi,
                                sys.system_loss_db,
                                20.0,
                                10.0,
                                0.0,
                                None,
                                pop_mgr.as_deref(),
                                water_weight,
                                coastline_attenuation,
                                coastline_falloff_m,
                                noise_model.as_ref(),
                            );
                        // A closed receiver means the sort changed: stop early.
                        if tx
                            .send((population, id, signature, breakdown.score))
                            .is_err()
                        {
                            break;
                        }
                    }
                    // Close the channel first so the repaint sees completion.
                    drop(tx);
                    ctx.request_repaint();
                });
            }
        }
        if changed {
            self.graph_display.node_sort_scores.publish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recalculation_retires_cached_scores_and_unpublished_worker_results() {
        let mut state = NodeSortScores {
            population: Some(false),
            topology: Some(3),
            ..Default::default()
        };
        state.signatures.insert(1, 42);
        state.area_entries.insert(1, (42, 10.0));
        state.publish();
        let (old_scores, old_revision) = state.snapshot();
        let old_scores = Arc::clone(old_scores);
        let (tx, rx) = mpsc::channel();
        tx.send((false, 1, 42, 11.0)).unwrap();
        state.rx = Some(rx);

        state.invalidate();

        let (scores, revision) = state.snapshot();
        assert_ne!(revision, old_revision);
        assert!(scores.is_empty());
        assert_eq!(old_scores[&1], 10.0);
        assert!(state.area_entries.is_empty());
        assert!(state.population_entries.is_empty());
        assert!(state.topology.is_none());
        assert!(state.is_pending());
        assert!(tx.send((false, 1, 42, 12.0)).is_err());
    }

    #[test]
    fn switching_between_area_and_population_retains_both_buckets() {
        let mut state = NodeSortScores {
            population: Some(false),
            area_settings: Some(11),
            population_settings: Some(22),
            topology: Some(3),
            ..Default::default()
        };
        state.signatures.insert(1, 42);
        state.area_entries.insert(1, (42, 100.0));
        state.population_entries.insert(1, (42, 2500.0));
        state.publish();
        assert_eq!(state.snapshot().0[&1], 100.0);

        state.population = Some(true);
        state.publish();
        assert_eq!(state.snapshot().0[&1], 2500.0);
        assert_eq!(state.area_entries.get(&1), Some(&(42, 100.0)));

        // Clearing one mode's settings leaves the other mode intact.
        state.population_settings = Some(99);
        state.entries_mut(true).clear();
        state.population = Some(false);
        state.publish();
        assert_eq!(state.snapshot().0[&1], 100.0);
    }
}
