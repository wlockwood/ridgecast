use super::{AmateurUiState, HamAnalysisWarning, HamCandidateLink, HamEvent};
use crate::amateur::HamLicense;
use crate::app::RidgeCastApp;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

impl AmateurUiState {
    /// Notes the current selection/settings fingerprint. A change restarts the 250 ms settle timer
    /// and cancels any running candidate-link analysis.
    pub fn observe_analysis_key(&mut self, key: String) {
        if key != self.observed_analysis_key {
            self.observed_analysis_key = key;
            self.analysis_changed_at = Instant::now();
            self.invalidate_candidate_link_analysis();
            self.started_analysis_key.clear();
            self.candidate_links.clear();
            self.analysis_warning = None;
            self.approved_analysis_key.clear();
            self.dismissed_analysis_key.clear();
        }
    }

    pub(crate) fn is_calculating_candidate_links(&self) -> bool {
        self.operation == Some("Candidate links")
    }

    pub(crate) fn candidate_link_worker_active(&self) -> bool {
        self.candidate_link_workers.load(Ordering::Acquire) > 0
    }

    pub(super) fn accepts_candidate_link_update(&self, revision: u64) -> bool {
        self.is_calculating_candidate_links() && revision == self.analysis_revision
    }

    fn invalidate_candidate_link_analysis(&mut self) {
        self.analysis_revision = self.analysis_revision.wrapping_add(1);
        self.analysis_generation
            .store(self.analysis_revision, Ordering::Release);
        self.analysis_download_cancel.store(0, Ordering::Release);
        if self.is_calculating_candidate_links() {
            self.operation = None;
            self.analysis_started_at = None;
            self.operation_progress = 0.0;
        }
    }

    pub(crate) fn stop_candidate_link_analysis(&mut self) {
        if self.is_calculating_candidate_links() {
            // Keep the started key so automatic analysis does not restart for the same inputs.
            self.invalidate_candidate_link_analysis();
            self.operation_message = "Candidate-link calculation stopped".into();
        }
    }

    /// True once two or more distinct locations are selected, the inputs have been stable for
    /// 250 ms, and this exact input set has not already been analyzed.
    pub fn analysis_ready(&self) -> bool {
        self.selected_location_count() >= 2
            && self.operation.is_none()
            && self.observed_analysis_key != self.started_analysis_key
            && self.analysis_changed_at.elapsed() >= Duration::from_millis(250)
    }

    /// Estimated analysis time: unordered location pairs times the smoothed per-pair cost.
    pub fn expected_analysis_seconds(&self) -> f64 {
        let count = self.selected_location_count();
        let pairs = count.saturating_mul(count.saturating_sub(1)) / 2;
        pairs as f64 * self.analysis_seconds_per_pair
    }

    /// Number of distinct locations among the selection (co-located licenses count once).
    pub fn selected_location_count(&self) -> usize {
        self.selected
            .values()
            .map(|license| ham_location_key(license.lat, license.lon))
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    /// Marks the current inputs as started and returns their key and the revision that results
    /// must match to be accepted.
    pub fn begin_analysis(&mut self) -> (String, u64) {
        self.started_analysis_key = self.observed_analysis_key.clone();
        self.operation = Some("Candidate links");
        self.operation_progress = 0.0;
        self.analysis_started_at = Some(Instant::now());
        self.analysis_download_cancel = Arc::new(AtomicU64::new(1));
        (self.started_analysis_key.clone(), self.analysis_revision)
    }

    /// True while a prediction above 2 s still awaits the user's approval, caching the warning
    /// details for the dialog.
    pub fn slow_analysis_needs_confirmation(&mut self) -> bool {
        if self.expected_analysis_seconds() <= 2.0
            || self.approved_analysis_key == self.observed_analysis_key
        {
            return false;
        }
        if self.dismissed_analysis_key == self.observed_analysis_key {
            return true;
        }
        if self
            .analysis_warning
            .as_ref()
            .is_none_or(|warning| warning.key != self.observed_analysis_key)
        {
            let selected_count = self.selected.len();
            let location_count = self.selected_location_count();
            self.analysis_warning = Some(HamAnalysisWarning {
                key: self.observed_analysis_key.clone(),
                selected_count,
                location_count,
                pair_count: location_count.saturating_mul(location_count.saturating_sub(1)) / 2,
                expected_seconds: self.expected_analysis_seconds(),
            });
        }
        true
    }
}

impl RidgeCastApp {
    /// Starts the candidate-link analysis for the selected hams once the selection has settled,
    /// any slow-run warning is approved, and two or more distinct locations exist.
    ///
    /// Every unordered pair of locations is evaluated on one worker thread, with progress and a
    /// cancellation check per pair. Only pairs that clear the SNR threshold in at least one
    /// direction are kept.
    pub(crate) fn maybe_start_selected_ham_link_analysis(&mut self, ctx: egui::Context) {
        if self.performance.is_running() {
            return;
        }
        let mut ids = self.amateur.selected.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        let analysis_key = format!(
            "{ids:?}|{:?}|{:.3}|{:.3}|{}|{:?}",
            self.amateur.selected_system_id,
            self.mesh.frequency_mhz,
            self.global_snr_threshold,
            land_cover_analysis_key(&self.land_cover_config),
            crate::engine::propagation::active_model().coverage_model(),
        );
        self.amateur.observe_analysis_key(analysis_key);
        if !self.amateur.analysis_ready() {
            return;
        }
        if self.amateur.slow_analysis_needs_confirmation() {
            return;
        }
        let grouped = group_hams_by_location(self.amateur.selected.values().cloned());
        if grouped.len() < 2 {
            return;
        }
        let system = self
            .amateur
            .selected_system_id
            .as_ref()
            .and_then(|id| self.mesh.system_for_selection(id))
            .cloned()
            .unwrap_or_default();
        let nodes: Vec<_> = grouped
            .iter()
            .map(|group| {
                let ham = &group[0];
                let location_key = ham_location_key(ham.lat, ham.lon);
                let name = if group.len() == 1 {
                    ham.callsign.clone()
                } else {
                    format!("{} +{} co-located", ham.callsign, group.len() - 1)
                };
                NodeProfile {
                    id: crate::graph::models::deterministic_id(&format!(
                        "fcc-location:{}:{}",
                        location_key.0, location_key.1
                    )),
                    name: name.clone(),
                    shortname: Some(name),
                    lat: ham.lat,
                    lon: ham.lon,
                    system_id: Some(system.id.clone()),
                    ..NodeProfile::default()
                }
                .resolve(Some(&system))
            })
            .collect();
        let (_, revision) = self.amateur.begin_analysis();
        self.calculations_stopped = false;
        let propagation_label = crate::engine::propagation::active_model()
            .coverage_model()
            .label();
        let model_label = if self.land_cover_config.enabled {
            format!("{propagation_label} + land cover")
        } else {
            format!("{propagation_label} (land cover disabled)")
        };
        self.amateur.operation_message = format!(
            "Evaluating {} candidate pairs with {model_label}",
            nodes.len() * (nodes.len() - 1) / 2,
        );
        self.amateur.candidate_links.clear();

        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let frequency = self.mesh.frequency_mhz;
        let threshold = self.global_snr_threshold;
        let tx = self.amateur.event_tx.clone();
        let generation = self.amateur.analysis_generation.clone();
        let download_cancel = self.amateur.analysis_download_cancel.clone();
        let active_workers = self.amateur.candidate_link_workers.clone();
        active_workers.fetch_add(1, Ordering::Release);
        let wake = ctx.clone();
        let run = move || {
            let started = Instant::now();
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
            );
            let total = nodes.len() * (nodes.len() - 1) / 2;
            let mut completed = 0usize;
            let mut last_progress = started;
            let mut viable = Vec::new();
            let propagation = HamPropagationContext {
                terrain: &terrain,
                land_cover: &land_cover,
                land_cover_config: &land_cover_config,
                frequency_mhz: frequency,
                generation: &generation,
                revision,
            };
            for i in 0..nodes.len() {
                for j in (i + 1)..nodes.len() {
                    if !propagation.is_current() {
                        return;
                    }
                    let a = &nodes[i];
                    let b = &nodes[j];
                    let distance =
                        crate::engine::terrain::haversine_distance_m(a.lat, a.lon, b.lat, b.lon);
                    let distance_km = (distance / 1000.0).max(0.001);
                    // Free-space loss (dB) for MHz and km. It is a lower bound on path loss, so
                    // a pair that fails even this ceiling skips the expensive terrain model.
                    let free_space = 32.44 + 20.0 * frequency.log10() + 20.0 * distance_km.log10();
                    let forward_ceiling = a.prediction_dbm() - free_space + b.antenna_gain_dbi
                        - b.system_loss_db
                        - b.rx_sensitivity_dbm;
                    let reverse_ceiling = b.prediction_dbm() - free_space + a.antenna_gain_dbi
                        - a.system_loss_db
                        - a.rx_sensitivity_dbm;
                    if forward_ceiling >= threshold || reverse_ceiling >= threshold {
                        let path_loss =
                            safe_ham_path_loss(&propagation, a, b, distance, free_space);
                        if !propagation.is_current() {
                            return;
                        }
                        let forward = a.prediction_dbm() - path_loss + b.antenna_gain_dbi
                            - b.system_loss_db
                            - b.rx_sensitivity_dbm;
                        let reverse = b.prediction_dbm() - path_loss + a.antenna_gain_dbi
                            - a.system_loss_db
                            - a.rx_sensitivity_dbm;
                        if forward >= threshold || reverse >= threshold {
                            viable.push(HamCandidateLink {
                                source_callsign: a.name.clone(),
                                target_callsign: b.name.clone(),
                                source_lat: a.lat,
                                source_lon: a.lon,
                                target_lat: b.lat,
                                target_lon: b.lon,
                                distance_m: distance,
                                snr_forward: forward,
                                snr_reverse: reverse,
                            });
                        }
                    }
                    completed += 1;
                    // Fast free-space rejections can outpace the UI's event drain.
                    if last_progress.elapsed() >= Duration::from_millis(100) {
                        if tx
                            .send(HamEvent::CandidateLinkProgress {
                                revision,
                                completed,
                                total,
                            })
                            .is_err()
                        {
                            return;
                        }
                        last_progress = Instant::now();
                        ctx.request_repaint();
                    }
                }
            }
            if !propagation.is_current() {
                return;
            }
            let _ = tx.send(HamEvent::CandidateLinks {
                revision,
                links: Arc::new(viable),
                elapsed_seconds: started.elapsed().as_secs_f64(),
                pair_count: total,
            });
            ctx.request_repaint();
        };
        std::thread::spawn(move || {
            struct Finished(Arc<AtomicUsize>, egui::Context);
            impl Drop for Finished {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Release);
                    self.1.request_repaint();
                }
            }
            let _finished = Finished(active_workers, wake);
            crate::engine::download_tracker::with_task_cancellation(download_cancel, run);
        });
    }
}

/// Shared read-only inputs for evaluating candidate-link path loss on the worker thread.
struct HamPropagationContext<'a> {
    terrain: &'a crate::engine::terrain::TerrainManager,
    land_cover: &'a crate::engine::landcover::LandCoverManager,
    land_cover_config: &'a crate::engine::landcover::LandCoverConfig,
    frequency_mhz: f64,
    generation: &'a AtomicU64,
    revision: u64,
}

impl HamPropagationContext<'_> {
    fn is_current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.revision
    }
}

/// Path loss in dB between two ham locations, or `f64::NAN` when the active P.1812 model cannot
/// evaluate the pair.
///
/// Degenerate pairs (co-located, unsupported frequency, bad terrain samples or heights) fall back
/// to `free_space_loss` for the other models. P.1812 gets NaN instead so a fake free-space result
/// is never presented as a P.1812 prediction. Runs terrain and land-cover reads, so worker-only.
fn safe_ham_path_loss(
    context: &HamPropagationContext<'_>,
    a: &ResolvedNodeProfile,
    b: &ResolvedNodeProfile,
    distance_m: f64,
    free_space_loss: f64,
) -> f64 {
    // Co-located licenses are common at clubs and PO boxes. ITM requires a
    // positive sample interval, so those pairs use the one-meter FSPL already
    // calculated above rather than crossing the C++ boundary with step_m=0.
    if ham_link_requires_free_space(distance_m, context.frequency_mhz) {
        if crate::engine::propagation::active_model()
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
        {
            return f64::NAN;
        }
        return free_space_loss;
    }
    // About one sample per 30 m (roughly the terrain resolution), bounded so short paths still
    // resolve and very long ones stay cheap.
    let points = ((distance_m / 30.0).ceil() as usize).clamp(10, 600);
    let elevation = context.terrain.generate_profile(
        a.lat,
        a.lon,
        b.lat,
        b.lon,
        points,
        Some(context.generation),
        context.revision,
    );
    if !context.is_current() {
        return f64::NAN;
    }
    let step_m = distance_m / elevation.len().saturating_sub(1).max(1) as f64;
    if elevation.len() < 2
        || !step_m.is_finite()
        || step_m <= 0.0
        || elevation.iter().any(|value| !value.is_finite())
        || !a.antenna_height_agl.is_finite()
        || !b.antenna_height_agl.is_finite()
    {
        if crate::engine::propagation::active_model()
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
        {
            return f64::NAN;
        }
        return free_space_loss;
    }

    let mut tx_clutter = 0.0;
    let mut rx_clutter = 0.0;
    let mut clutter_profile: Vec<f64> = Vec::new();
    let mut class_profile: Vec<u8> = Vec::new();
    let tx_class;
    let rx_class;
    if context.land_cover_config.enabled {
        ensure_ham_land_cover_path(context, a, b, elevation.len());
        if !context.is_current() {
            return f64::NAN;
        }
        let classes = context.land_cover.generate_class_profile(
            a.lat,
            a.lon,
            b.lat,
            b.lon,
            elevation.len(),
            Some(context.generation),
            context.revision,
        );
        if classes.len() == elevation.len() {
            tx_class = classes.first().copied().unwrap_or(0);
            rx_class = classes.last().copied().unwrap_or(0);
            tx_clutter = context.land_cover_config.clutter_height(tx_class);
            rx_clutter = context.land_cover_config.clutter_height(rx_class);
            // Bare earth stays bare; the clutter layer is charged as traversal
            // loss instead of being diffracted over.
            clutter_profile = classes
                .iter()
                .map(|class| context.land_cover_config.clutter_height(*class))
                .collect();
            class_profile = classes;
        }
    }

    let tx_h = a.height_agl_over(tx_clutter);
    let rx_h = b.height_agl_over(rx_clutter);
    if !context.land_cover_config.enabled {
        clutter_profile = vec![0.0; elevation.len()];
    }
    let result = crate::engine::propagation::calculate_path_loss_with_terminal_clutter(
        context.frequency_mhz,
        tx_h,
        rx_h,
        step_m,
        &elevation,
        crate::engine::propagation::TerminalContext {
            receiver_at_start: false,
            endpoints: Some([(a.lat, a.lon), (b.lat, b.lon)]),
            clutter_profile: if crate::engine::propagation::active_model()
                == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                && context.land_cover_config.enabled
                && class_profile.contains(&0)
            {
                None
            } else {
                Some(&clutter_profile)
            },
            tx_height_agl_m: tx_h,
            rx_height_agl_m: rx_h,
            tx_clutter_m: tx_clutter,
            rx_clutter_m: rx_clutter,
        },
    )
    .path_loss_db;
    if result.is_finite() {
        let mut full_loss = result;
        if crate::engine::propagation::uses_legacy_clutter_penalty() {
            full_loss += crate::engine::itm_dsm::clutter_excess_db(
                result,
                &elevation,
                &clutter_profile,
                &class_profile,
                // No LiDAR is prepared on this path, so there is no measured
                // density and every step keeps the one its class implies.
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                tx_h,
                rx_h,
                step_m,
                context.frequency_mhz,
                context.land_cover_config,
            );
        }
        full_loss
    } else if crate::engine::propagation::active_model()
        == crate::engine::propagation::PropagationModel::ItuRP1812Complete
    {
        f64::NAN
    } else {
        free_space_loss
    }
}

/// Loads every land-cover tile a straight path crosses so the class profile has no gaps.
fn ensure_ham_land_cover_path(
    context: &HamPropagationContext<'_>,
    a: &ResolvedNodeProfile,
    b: &ResolvedNodeProfile,
    points: usize,
) {
    // Class-profile generation only reads loaded tiles. Load every 1-degree
    // tile crossed by this path first so missing NLCD data cannot silently
    // become zero clutter in a ham candidate calculation.
    let mut seen_tiles = std::collections::HashSet::new();
    for index in 0..points {
        if !context.is_current() {
            return;
        }
        let ratio = index as f64 / points.saturating_sub(1).max(1) as f64;
        let lat = a.lat + (b.lat - a.lat) * ratio;
        let lon = a.lon + (b.lon - a.lon) * ratio;
        if seen_tiles.insert((lat.floor() as i32, lon.floor() as i32)) {
            let _ = context.land_cover.fetch_tile_for_point(lat, lon);
        }
    }
}

/// True when ITM cannot be run: nearly co-located endpoints (under 1 m) or a frequency outside
/// ITM's 20 MHz to 20 GHz validity range.
pub(super) fn ham_link_requires_free_space(distance_m: f64, frequency_mhz: f64) -> bool {
    distance_m < 1.0 || !(20.0..=20_000.0).contains(&frequency_mhz)
}

/// Fixed-point (1e-6 degree) key identifying one physical location in sets and maps.
pub(super) fn ham_location_key(lat: f64, lon: f64) -> (i64, i64) {
    // Census matches and ZIP fallbacks reuse exact coordinates. Quantizing to
    // roughly ten centimeters also absorbs harmless floating-point roundoff
    // when the same cached location is read through different queries.
    (
        (lat * 1_000_000.0).round() as i64,
        (lon * 1_000_000.0).round() as i64,
    )
}

/// Groups licenses sharing a location (see `ham_location_key`), ordered by key, each group sorted
/// by callsign so its first entry is a stable representative.
pub(super) fn group_hams_by_location(
    licenses: impl IntoIterator<Item = HamLicense>,
) -> Vec<Vec<HamLicense>> {
    let mut groups = std::collections::BTreeMap::<(i64, i64), Vec<HamLicense>>::new();
    for license in licenses {
        groups
            .entry(ham_location_key(license.lat, license.lon))
            .or_default()
            .push(license);
    }
    groups
        .into_values()
        .map(|mut group| {
            group.sort_by(|left, right| left.callsign.cmp(&right.callsign));
            group
        })
        .collect()
}

/// Stable string fingerprint of the land-cover settings that affect link results; the maps are
/// sorted because `HashMap` iteration order is arbitrary.
pub(super) fn land_cover_analysis_key(
    config: &crate::engine::landcover::LandCoverConfig,
) -> String {
    let mut heights = config.clutter_heights.iter().collect::<Vec<_>>();
    heights.sort_unstable_by_key(|(class, _)| **class);
    let mut densities = config.clutter_densities.iter().collect::<Vec<_>>();
    densities.sort_unstable_by_key(|(class, _)| **class);
    format!("{}:{heights:?}:{densities:?}", config.enabled)
}
