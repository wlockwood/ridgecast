//! Owner-specific generations prevent refresh and document races.
use super::LinkEvaluationIdentity;
use crate::link_profile::{ProfileDiagnosticsRequest, ProfileSnapshot, analyze_profile};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

pub(crate) struct ProfileManagers<'a> {
    pub terrain: &'a crate::engine::terrain::TerrainManager,
    pub land_cover: &'a crate::engine::landcover::LandCoverManager,
    pub population: &'a crate::engine::population::PopulationManager,
}

/// Each submission owns a fresh channel. Dropping the job also drops any
/// queued reply, even if cancellation raced with the worker's final send.
pub(crate) struct InterferenceJob {
    cancel: crate::analysis::jobs::CancellationToken,
    download_generation: u64,
    terrain: Weak<crate::engine::terrain::TerrainManager>,
    land_cover: Weak<crate::engine::landcover::LandCoverManager>,
    revisions: [u64; 2],
    #[cfg(test)]
    pub worker: std::thread::JoinHandle<()>,
    receiver:
        mpsc::Receiver<Result<Box<crate::headless::interference::LinkScenarioReport>, String>>,
}

impl InterferenceJob {
    pub fn start(
        request: crate::headless::interference::ScenarioRequest,
        terrain: Arc<crate::engine::terrain::TerrainManager>,
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
        population: Arc<crate::engine::population::PopulationManager>,
    ) -> Self {
        let cancel = crate::analysis::jobs::CancellationToken::new();
        let worker_cancel = cancel.clone();
        let download_generation = crate::engine::download_tracker::cancel_all_generation();
        let revisions = [
            terrain.configuration_revision(),
            land_cover.worldcover_configuration_revision(),
        ];
        let terrain_source = Arc::downgrade(&terrain);
        let cover_source = Arc::downgrade(&land_cover);
        let (tx, receiver) = mpsc::channel();
        let _worker = std::thread::spawn(move || {
            if revisions.iter().any(|v| !v.is_multiple_of(2)) {
                let _ = tx.send(Err(
                    "Terrain or WorldCover update in progress. Run the scenario again.".into(),
                ));
                return;
            }
            let root = terrain
                .cache_dir()
                .parent()
                .unwrap_or(terrain.cache_dir())
                .to_owned();
            let engine = crate::headless::Engine::from_shared_managers(
                &root,
                terrain,
                land_cover,
                population,
                request.settings.propagation.clone(),
                request.settings.land_cover.clone(),
            );
            let result = crate::engine::download_tracker::with_download_generation(
                download_generation,
                || {
                    crate::headless::interference::run(&engine, &request, &worker_cancel)
                        .map(Box::new)
                },
            );
            if !worker_cancel.is_canceled() {
                let _ = tx.send(result);
            }
        });
        Self {
            cancel,
            download_generation,
            terrain: terrain_source,
            land_cover: cover_source,
            revisions,
            #[cfg(test)]
            worker: _worker,
            receiver,
        }
    }
    pub fn poll(
        &self,
        terrain: &Arc<crate::engine::terrain::TerrainManager>,
        land_cover: &Arc<crate::engine::landcover::LandCoverManager>,
    ) -> Option<Result<Box<crate::headless::interference::LinkScenarioReport>, String>> {
        // A completed reply can sit in the channel across a publication.
        // Check identities and stable (even) generations after reading it.
        let reply = self.receiver.try_recv();
        if self.terrain.as_ptr() != Arc::as_ptr(terrain)
            || self.land_cover.as_ptr() != Arc::as_ptr(land_cover)
            || self.revisions.iter().any(|v| !v.is_multiple_of(2))
            || self.revisions
                != [
                    terrain.configuration_revision(),
                    land_cover.worldcover_configuration_revision(),
                ]
        {
            return Some(Err(
                "Terrain or WorldCover changed. Run the scenario again.".into(),
            ));
        }
        if !crate::engine::download_tracker::is_cancel_generation_current(self.download_generation)
        {
            return Some(Err("Downloads canceled. Run the scenario again.".into()));
        }
        match reply {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("Interference worker stopped.".into()))
            }
        }
    }
}
impl Drop for InterferenceJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Synchronous preparation shared by the desktop and export workers.
pub(crate) fn build_profile_snapshot(
    identity: &LinkEvaluationIdentity,
    managers: ProfileManagers<'_>,
    cancel: &Arc<AtomicBool>,
    canceled: &dyn Fn() -> bool,
    require_observed_terrain: bool,
) -> Result<ProfileSnapshot, String> {
    if canceled() {
        return Err("Preparation canceled".into());
    }
    let input = crate::link_eval::ProfileInput {
        source: identity.source.clone(),
        target: identity.target.clone(),
        frequency_mhz: identity.frequency_mhz,
        land_cover: identity.land_cover.clone(),
        propagation: identity.propagation.clone(),
    };
    let terrain_config = managers.terrain.config();
    let evaluation = crate::link_eval::prepare_link_profile_cancellable(
        &input.source,
        &input.target,
        input.frequency_mhz,
        managers.terrain,
        managers.land_cover,
        &input.land_cover,
        &input.propagation,
        cancel,
        canceled,
        require_observed_terrain,
    )
    .ok_or_else(|| {
        if require_observed_terrain {
            "Terrain or land cover required for this profile is unavailable."
        } else {
            "Preparation stopped or no terrain is available; refresh to retry"
        }
        .to_owned()
    })?;
    let endpoints = [input.source.clone(), input.target.clone()];
    let geometry = analyze_profile(
        ProfileDiagnosticsRequest {
            evaluation: &evaluation,
            endpoints: &endpoints,
            configured_heights_m: [
                input.source.antenna_height_agl,
                input.target.antenna_height_agl,
            ],
        },
        canceled,
    )?;
    let budgets = crate::engine::path_budget::build_directional_budgets(
        &evaluation,
        &endpoints,
        crate::engine::path_budget::BudgetContext {
            land_cover: managers.land_cover,
            population: Some(managers.population),
            ambient_noise: &identity.ambient_noise,
            reference: crate::engine::path_budget::ReferenceLevel::NoiseFloor,
            canceled,
        },
    );
    let mut surface_classes: Vec<_> = evaluation
        .landcover_classes
        .iter()
        .map(|&class| crate::engine::landcover::LandCoverConfig::effective_class(class) as u8)
        .collect();
    surface_classes.sort_unstable();
    surface_classes.dedup();
    if canceled() {
        return Err("Preparation canceled".into());
    }
    Ok(ProfileSnapshot {
        input,
        terrain_config,
        ambient_noise: identity.ambient_noise.clone(),
        evaluation: Arc::new(evaluation),
        geometry,
        budgets,
        surface_classes,
    })
}

/// One background build of a link-profile snapshot (terrain, geometry and path budgets).
/// Dropping or canceling it stops the worker, which then sends nothing.
pub(crate) struct ProfileBuildJob {
    pub token: ProfileJobToken,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Result<Arc<ProfileSnapshot>, String>>,
    finished: bool,
    /// Download-cancel generation at start; a later "cancel downloads" invalidates this job too.
    download_generation: u64,
}
impl ProfileBuildJob {
    /// Spawns the worker thread; the UI polls with [`ProfileBuildJob::poll`].
    pub fn start(
        token: ProfileJobToken,
        terrain: Arc<crate::engine::terrain::TerrainManager>,
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
        population: Arc<crate::engine::population::PopulationManager>,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let identity = token.identity.clone();
        let (tx, receiver) = mpsc::channel();
        let download_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let canceled = || {
                worker_cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::is_cancel_generation_current(
                        download_generation,
                    )
            };
            let result = crate::engine::download_tracker::with_download_generation(
                download_generation,
                || {
                    build_profile_snapshot(
                        &identity,
                        ProfileManagers {
                            terrain: &terrain,
                            land_cover: &land_cover,
                            population: &population,
                        },
                        &worker_cancel,
                        &canceled,
                        false,
                    )
                    .map(Arc::new)
                },
            );
            if !canceled() {
                let _ = tx.send(result);
            }
        });
        Self {
            token,
            cancel,
            receiver,
            finished: false,
            download_generation,
        }
    }
    /// True once a result was delivered or the job was canceled; a finished job never yields again.
    pub fn is_finished(&self) -> bool {
        self.finished
    }
    /// Whether this job was started for exactly these inputs (ignoring generation and document).
    pub fn matches(&self, input: &crate::link_eval::ProfileInput) -> bool {
        self.token.identity.source == input.source
            && self.token.identity.target == input.target
            && self.token.identity.frequency_mhz == input.frequency_mhz
            && self.token.identity.land_cover == input.land_cover
            && self.token.identity.propagation == input.propagation
    }
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.finished = true;
    }
    /// Non-blocking check, once per frame. Returns `None` while running, after delivery, or when
    /// the job is stale against `current` (it is canceled and its result dropped). A canceled
    /// download generation or a dead worker produces an `Err` to show in the UI.
    pub fn poll(
        &mut self,
        current: &ProfileJobToken,
    ) -> Option<Result<Arc<ProfileSnapshot>, String>> {
        if self.finished {
            return None;
        }
        if !accepts_result(current, &self.token, &current.identity) {
            self.cancel();
            return None;
        }
        if !crate::engine::download_tracker::is_cancel_generation_current(self.download_generation)
        {
            self.cancel();
            return Some(Err("Preparation canceled; refresh to retry".into()));
        }
        match self.receiver.try_recv() {
            Ok(result) => {
                self.finished = true;
                Some(result)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.finished = true;
                Some(Err("Profile worker stopped; refresh to retry".into()))
            }
        }
    }
}
impl Drop for ProfileBuildJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Inputs for a transmit-height search against an already prepared profile snapshot.
#[derive(Clone)]
pub(crate) struct HeightSolveRequest {
    pub token: ProfileJobToken,
    pub snapshot: Arc<ProfileSnapshot>,
    pub params: crate::solve_height::SolveHeightParams,
}
/// A solved antenna-height candidate with its re-evaluated profile, ready to preview or apply.
pub(crate) struct HeightProposal {
    pub request: HeightSolveRequest,
    pub result: crate::solve_height::SolveHeightResult,
    pub evaluation: Arc<crate::engine::parallel::LinkEvaluation>,
    pub geometry: crate::link_profile::ProfileGeometry,
    pub budgets: [Result<crate::link_profile::DirectionalBudget, String>; 2],
    pub search_step_m: f64,
}
impl HeightProposal {
    /// The `(before, after)` node pairs that applying this proposal would change.
    ///
    /// Empty if the solve failed. Only endpoints the solve mode owns are included, and nodes
    /// that no longer exist or already have this height are skipped.
    pub fn network_edits(
        &self,
        mesh: &crate::graph::routing::MeshNetwork,
    ) -> Vec<(
        crate::graph::models::NodeProfile,
        crate::graph::models::NodeProfile,
    )> {
        use crate::solve_height::SolveHeightEndpoints;
        if !self.result.solved {
            return Vec::new();
        }
        let mode = self.request.params.endpoints;
        let changes = [
            (
                self.request.snapshot.input.source.id,
                self.result.source_height_m,
                matches!(
                    mode,
                    SolveHeightEndpoints::Source
                        | SolveHeightEndpoints::BothEqual
                        | SolveHeightEndpoints::BothIndependent
                ),
            ),
            (
                self.request.snapshot.input.target.id,
                self.result.target_height_m,
                matches!(
                    mode,
                    SolveHeightEndpoints::Target
                        | SolveHeightEndpoints::BothEqual
                        | SolveHeightEndpoints::BothIndependent
                ),
            ),
        ];
        changes
            .into_iter()
            .filter_map(|(id, height, owned)| {
                if !owned || !height.is_finite() {
                    return None;
                }
                let before = mesh.get_node(id)?.clone();
                let mut after = before.clone();
                after.antenna_height_agl = Some(height);
                (after != before).then_some((before, after))
            })
            .collect()
    }
}

/// Height-search resolution in meters: finer for single-endpoint searches over a low ceiling,
/// coarser when both endpoints vary independently.
pub(crate) fn search_step(params: crate::solve_height::SolveHeightParams) -> f64 {
    if params.endpoints == crate::solve_height::SolveHeightEndpoints::BothIndependent {
        if params.max_height_m <= 40. { 1. } else { 2. }
    } else if params.max_height_m <= 60. {
        0.5
    } else {
        1.
    }
}
/// Whether a stored request still answers the current token and solver parameters.
pub(crate) fn solve_request_matches(
    request: &HeightSolveRequest,
    token: &ProfileJobToken,
    params: crate::solve_height::SolveHeightParams,
) -> bool {
    accepts_result(token, &request.token, &token.identity) && request.params == params
}

/// Runs the height search and re-evaluates the path at the solved heights.
///
/// Blocking and CPU-heavy: call from a worker. Returns `Err` if `cancel` is set at any of the
/// checkpoints or propagation is unavailable. The land-cover loss is measured against a
/// bare-ground path at the same heights.
pub(crate) fn build_height_proposal(
    request: HeightSolveRequest,
    cancel: Arc<AtomicBool>,
) -> Result<Arc<HeightProposal>, String> {
    let snapshot = &request.snapshot;
    let src = &snapshot.input.source;
    let dst = &snapshot.input.target;
    let result = crate::solve_height::solve_height_worker(
        &snapshot.evaluation,
        src,
        dst,
        request.params,
        &snapshot.input.land_cover,
        cancel.clone(),
    );
    let canceled = || cancel.load(Ordering::Relaxed);
    if canceled() {
        return Err("Height search canceled".into());
    }
    let mut endpoints = [src.clone(), dst.clone()];
    endpoints[0].antenna_height_agl = result.source_height_m;
    endpoints[1].antenna_height_agl = result.target_height_m;
    let mut evaluation = (*snapshot.evaluation).clone();
    let profile = crate::solve_height::make_link_profile(
        &evaluation,
        &endpoints[0],
        &endpoints[1],
        result.source_height_m,
        result.target_height_m,
    );
    // Compare with the same bare-ground baseline used by preparation.
    let mut bare = crate::solve_height::make_link_profile(
        &evaluation,
        &endpoints[0],
        &endpoints[1],
        result.source_height_m,
        result.target_height_m,
    );
    bare.elevation_profile = evaluation.terrain_profile.clone();
    bare.clutter_profile = Some(vec![0.; bare.elevation_profile.len()]);
    bare.tx_clutter_m = 0.;
    bare.rx_clutter_m = 0.;
    bare.tx_class = 0;
    bare.rx_class = 0;
    bare.tx_height_m = endpoints[0].height_agl_over(0.);
    bare.rx_height_m = endpoints[1].height_agl_over(0.);
    bare.tx_height_agl_m = bare.tx_height_m;
    bare.rx_height_agl_m = bare.rx_height_m;
    let base = crate::engine::parallel::calculate_links_parallel_with_settings(
        std::slice::from_ref(&bare),
        &evaluation.propagation,
    );
    let base = base
        .first()
        .ok_or("Candidate propagation unavailable")?
        .path_loss_db;
    let calculated = crate::engine::parallel::calculate_links_parallel_with_settings(
        std::slice::from_ref(&profile),
        &evaluation.propagation,
    );
    let calculated = calculated
        .first()
        .ok_or("Candidate propagation unavailable")?;
    evaluation.tx_height_m = profile.tx_height_m;
    evaluation.rx_height_m = profile.rx_height_m;
    evaluation.path_loss_db = calculated.path_loss_db;
    evaluation.provenance = crate::engine::propagation::PredictionProvenance::with_settings(
        calculated.method,
        &evaluation.propagation,
    );
    if snapshot.input.land_cover.enabled && evaluation.propagation.uses_legacy_clutter_penalty() {
        evaluation.path_loss_db += crate::engine::itm_dsm::clutter_excess_db_with_settings(
            &evaluation.propagation,
            calculated.path_loss_db,
            &evaluation.profile,
            &evaluation.clutter_profile,
            &evaluation.landcover_classes,
            crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
            profile.tx_height_m,
            profile.rx_height_m,
            profile.step_m,
            evaluation.freq_mhz,
            &snapshot.input.land_cover,
        );
    }
    if canceled() {
        return Err("Height search canceled".into());
    }
    evaluation.landcover_loss_db = evaluation.path_loss_db - base;
    let geometry = analyze_profile(
        ProfileDiagnosticsRequest {
            evaluation: &evaluation,
            endpoints: &endpoints,
            configured_heights_m: [result.source_height_m, result.target_height_m],
        },
        &canceled,
    )?;
    let budgets = crate::engine::path_budget::budgets_with_retained_references(
        &evaluation,
        &endpoints,
        &snapshot.budgets,
        &canceled,
    );
    if canceled() {
        return Err("Height search canceled".into());
    }
    let search_step_m = search_step(request.params);
    Ok(Arc::new(HeightProposal {
        request,
        result,
        evaluation: Arc::new(evaluation),
        geometry,
        budgets,
        search_step_m,
    }))
}

/// The retained profile as CSV text, one row per sample. `drawn_ground_m` is the ground height
/// as plotted, which differs from `ground_elevation_m` when `flatten` straightens the path.
pub(crate) fn profile_csv(snapshot: &ProfileSnapshot, flatten: bool) -> String {
    use std::fmt::Write;
    let mut csv = String::from(
        "distance_m,ground_elevation_m,clutter_height_m,surface_elevation_m,land_cover_class,drawn_ground_m\n",
    );
    let frame = crate::link_profile::ProfileFrame {
        path_length_m: snapshot.evaluation.distance_m,
        flatten,
    };
    for sample in &snapshot.geometry.samples {
        let _ = writeln!(
            csv,
            "{:.3},{:.3},{:.3},{:.3},{},{:.3}",
            sample.distance_from_a_m,
            sample.ground_m,
            sample.surface_m - sample.ground_m,
            sample.surface_m,
            sample.class,
            frame.terrain_y(sample.distance_from_a_m, sample.ground_m)
        );
    }
    csv
}

#[derive(Clone, Copy)]
pub(crate) enum ProfileCopyFormat {
    Csv,
    Inputs,
}

pub(crate) fn profile_inputs_text(snapshot: &ProfileSnapshot) -> String {
    use crate::app::ui::link_profile::{annotations::reference_label, inputs::surface_summary};
    use std::fmt::Write as _;

    let mut text = format!(
        "Link Profile frozen inputs\n{} → {}\n{} · {:.3} MHz\nBare-ground DEM: {}\n{}\nLand-cover clutter: {}\n",
        snapshot.input.source.name,
        snapshot.input.target.name,
        snapshot.evaluation.provenance.badge(),
        snapshot.input.frequency_mhz,
        snapshot.evaluation.terrain_source_summary,
        surface_summary(&snapshot.evaluation.surface_status).text,
        if snapshot.input.land_cover.enabled {
            "enabled"
        } else {
            "disabled"
        },
    );
    for (side, node) in [("A", &snapshot.input.source), ("B", &snapshot.input.target)] {
        let _ = writeln!(
            text,
            "{side} · {} · {:.2} m {} · TX {:.1} dBm · Gain {:.1} dBi · Loss {:.1} dB · RX sensitivity {:.1} dBm · Noise figure {:.1} dB · Bandwidth {:.0} Hz",
            node.name,
            node.antenna_height_agl,
            reference_label(node.antenna_height_reference),
            node.tx_power_dbm,
            node.antenna_gain_dbi,
            node.system_loss_db,
            node.rx_sensitivity_dbm,
            node.receiver_noise_figure_db,
            node.noise_equivalent_bandwidth_hz
        );
    }
    for (direction, result) in ["A → B", "B → A"].into_iter().zip(&snapshot.budgets) {
        match result {
            Ok(result) => {
                let _ = writeln!(
                    text,
                    "{direction} receiver reference {:.1} dBm · Margin {:.1} dB",
                    result.budget.reference_level_dbm, result.budget.fade_margin_db
                );
            }
            Err(reason) => {
                let _ = writeln!(text, "{direction} receiver reference unavailable. {reason}");
            }
        }
    }
    text
}

impl crate::app::state::LinkProfile {
    pub(crate) fn poll_link_profile_export(&mut self) {
        let Some(rx) = &self.export_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.export_status = match result {
                    Ok(()) => "Link Profile data copied".into(),
                    Err(error) => error,
                };
                self.export_rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.export_status = "Profile copy worker stopped".into();
                self.export_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Copies retained sample data or inputs to the clipboard on a worker.
    pub(crate) fn start_link_profile_export(&mut self, format: ProfileCopyFormat) {
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if self.export_rx.is_some() {
            return;
        }
        let flatten = self.ui.flatten;
        let kind = match format {
            ProfileCopyFormat::Csv => "profile CSV",
            ProfileCopyFormat::Inputs => "frozen profile inputs",
        };
        let (tx, rx) = mpsc::channel();
        self.export_rx = Some(rx);
        self.export_status = format!("Copying {kind}…");
        std::thread::spawn(move || {
            let result = (|| {
                let text = match format {
                    ProfileCopyFormat::Csv => profile_csv(&snapshot, flatten),
                    ProfileCopyFormat::Inputs => profile_inputs_text(&snapshot),
                };
                let mut clipboard = arboard::Clipboard::new()
                    .map_err(|error| format!("Clipboard unavailable: {error}"))?;
                clipboard
                    .set_text(text)
                    .map_err(|error| format!("Could not copy {kind}: {error}"))
            })();
            let _ = tx.send(result);
        });
    }
}

/// Names one build request: what was asked (`identity`, including the document epoch) and which
/// refresh it was (`generation`). Results are accepted only if both are still current.
#[derive(Clone, PartialEq)]
pub(crate) struct ProfileJobToken {
    pub identity: LinkEvaluationIdentity,
    pub generation: u64,
}
/// Whether a result tagged `received` should replace what is `pending` now: it must be the same
/// request (identity and generation) and that identity must still match `current`.
pub(crate) fn accepts_result(
    pending: &ProfileJobToken,
    received: &ProfileJobToken,
    current: &LinkEvaluationIdentity,
) -> bool {
    pending == received && &received.identity == current
}

#[cfg(test)]
mod tests {
    use super::*;
    fn token() -> ProfileJobToken {
        let radio = crate::headless::link::default_receiver();
        ProfileJobToken {
            generation: 2,
            identity: LinkEvaluationIdentity {
                document_epoch: 1,
                authored_revision: 0,
                propagation: Default::default(),
                land_cover: Default::default(),
                ambient_noise: Default::default(),
                frequency_mhz: 915.,
                source: radio.clone(),
                target: radio,
            },
        }
    }
    fn completed_job(
        token: ProfileJobToken,
        result: Result<Arc<ProfileSnapshot>, String>,
    ) -> ProfileBuildJob {
        let (tx, receiver) = mpsc::channel();
        tx.send(result).unwrap();
        ProfileBuildJob {
            token,
            cancel: Arc::new(AtomicBool::new(false)),
            receiver,
            finished: false,
            download_generation: crate::engine::download_tracker::cancel_all_generation(),
        }
    }
    #[test]
    fn link_profile_rapid_refresh_rejects_late_completion() {
        let old = token();
        let mut current = old.clone();
        current.generation += 2;
        let mut job = completed_job(old, Err("Old worker".into()));
        assert!(job.poll(&current).is_none());
        assert!(job.is_finished());
        let mut latest = completed_job(current.clone(), Err("Current error".into()));
        assert_eq!(
            latest.poll(&current).unwrap().err().as_deref(),
            Some("Current error")
        );
        assert!(latest.poll(&current).is_none());
    }
    #[test]
    fn link_profile_cancel_and_explicit_retry() {
        let current = token();
        let mut canceled = completed_job(current.clone(), Err("Late result".into()));
        canceled.cancel();
        assert!(canceled.poll(&current).is_none());
        let mut retry = completed_job(current.clone(), Err("Retry result".into()));
        assert_eq!(
            retry.poll(&current).unwrap().err().as_deref(),
            Some("Retry result")
        );
    }
    #[test]
    fn link_profile_source_change_rejects_old_generation() {
        let old = token();
        let mut current = old.clone();
        current.generation += 1;
        assert!(!accepts_result(&current, &old, &current.identity));
        current.identity.ambient_noise.adjacent_band_desense_db += 1.;
        assert!(!accepts_result(&current, &current, &old.identity));
    }
    #[test]
    fn link_profile_rejects_old_refresh_generation() {
        let pending = token();
        let mut old = pending.clone();
        old.generation -= 1;
        assert!(!accepts_result(&pending, &old, &pending.identity));
    }
    #[test]
    fn link_profile_rejects_replaced_document() {
        let pending = token();
        let mut old = pending.clone();
        old.identity.document_epoch = 0;
        assert!(!accepts_result(&pending, &old, &pending.identity));
    }
    #[test]
    fn link_profile_accepts_matching_completion() {
        let pending = token();
        assert!(accepts_result(&pending, &pending, &pending.identity));
    }
}
