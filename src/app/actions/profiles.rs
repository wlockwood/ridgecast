use super::*;

impl RidgeCastApp {
    /// Starts a worker that samples SNR along one link for the map overlay. Skipped if an
    /// identical request (same endpoints and inputs) is already pending; the reply carries the
    /// identity so results for outdated inputs can be discarded.
    pub(crate) fn request_link_path(
        &mut self,
        kind: crate::app::LinkPathKind,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        endpoints: [(f64, f64); 2],
    ) {
        let Some(identity) = self.link_evaluation_identity(source_id, target_id) else {
            return;
        };
        if self
            .link_inspection
            .link_eval_pending
            .get(&(kind, source_id, target_id))
            == Some(&identity)
        {
            return;
        }
        let source = identity.source.clone();
        let target = identity.target.clone();
        self.link_inspection
            .link_eval_pending
            .insert((kind, source_id, target_id), identity.clone());
        let mesh = self.mesh.graph_edit_snapshot();
        let terrain_manager = self.terrain_manager.clone();
        let land_cover_manager = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let tx = self.link_inspection.link_eval_tx.clone();
        let propagation = identity.propagation.clone();
        std::thread::spawn(move || {
            let _snapshot =
                crate::engine::propagation::enter_settings_snapshot(identity.propagation.clone());
            let points = evaluate_link_along_path(
                &mesh,
                &terrain_manager,
                &land_cover_manager,
                &land_cover_config,
                &source,
                &target,
                &propagation,
            );
            let _ = tx.send(crate::app::LinkEvaluationMessage::Path {
                kind,
                source_id,
                target_id,
                endpoints,
                points,
                identity,
            });
        });
    }

    /// Captures every input a link evaluation depends on, for staleness checks. `None` if an
    /// endpoint no longer resolves or the inputs cannot be scheduled (invalid radio settings).
    pub(crate) fn link_evaluation_identity(
        &self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) -> Option<crate::app::LinkEvaluationIdentity> {
        let source = self.mesh.resolve_node(source_id)?;
        let target = self.mesh.resolve_node(target_id)?;
        let identity = crate::app::LinkEvaluationIdentity {
            document_epoch: self.network_document.epoch,
            authored_revision: self.network_document.revision,
            propagation: self.radio_settings.propagation_settings.clone(),
            land_cover: self.land_cover_config.clone(),
            frequency_mhz: source
                .radio
                .pair_mhz(target.radio, self.mesh.frequency_mhz)?,
            ambient_noise: self.mesh.config.ambient_noise.clone(),
            source,
            target,
        };
        identity.has_schedulable_inputs().then_some(identity)
    }

    /// Restrict optional footprint estimates to the detailed point study.
    /// Identity comparison makes an old estimate read-only on a layer change.
    pub(crate) fn point_profile_identity(
        &self,
        source: u32,
        target: u32,
    ) -> Option<crate::app::LinkEvaluationIdentity> {
        let mut identity = self.link_evaluation_identity(source, target)?;
        identity.propagation.point_buildings = self.viewshed.point_buildings();
        Some(identity)
    }

    /// Starts (or refreshes) the Link Profile build for a pair. Does nothing if an identical
    /// job is already running. A refresh of the same pair keeps the prior result visible but
    /// read-only; a different pair clears it. Invalid inputs set a failed status instead.
    pub(crate) fn request_link_profile(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        let Some(identity) = self.point_profile_identity(source_id, target_id) else {
            self.profile.job = None;
            self.profile.identity = None;
            self.link_inspection.evaluate_link = Some((source_id, target_id, None));
            self.profile.failed = true;
            self.profile.status =
                "Invalid profile inputs; correct endpoints or radio settings and refresh".into();
            self.profile.cancel_height_proposal();
            return;
        };
        let input = crate::link_eval::ProfileInput {
            source: identity.source.clone(),
            target: identity.target.clone(),
            frequency_mhz: identity.frequency_mhz,
            land_cover: identity.land_cover.clone(),
            propagation: identity.propagation.clone(),
        };
        if self.profile.identity.as_ref() == Some(&identity)
            && self
                .profile
                .job
                .as_ref()
                .is_some_and(|job| job.matches(&input))
        {
            return;
        }
        let same_pair = self.profile.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.input.source.id == source_id && snapshot.input.target.id == target_id
        }) && self
            .profile
            .accepted_token
            .as_ref()
            .is_some_and(|token| token.identity.document_epoch == identity.document_epoch);
        if !same_pair {
            self.profile.snapshot = None;
            self.profile.accepted_token = None;
            self.profile.ui.selected_sample = None;
        }
        self.profile.generation = self.profile.generation.wrapping_add(1);
        self.profile.identity = Some(identity.clone());
        self.profile.failed = false;
        self.profile.cancel_height_proposal();
        self.link_inspection.evaluate_link = Some((
            source_id,
            target_id,
            self.profile
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.evaluation.clone()),
        ));
        self.profile.status = if same_pair {
            "Refreshing; prior result remains read-only".into()
        } else {
            "Preparing terrain and LiDAR".into()
        };
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity,
            generation: self.profile.generation,
        };
        self.profile.job = Some(crate::app::link_profile_jobs::ProfileBuildJob::start(
            token,
            self.terrain_manager.clone(),
            self.land_cover_manager.clone(),
            self.population_manager.clone(),
        ));
    }

    /// Drops the in-flight profile job and any height proposal after a terrain, land-cover or
    /// population source changed, so results built from the old data are never accepted.
    pub(crate) fn invalidate_link_profile_sources(&mut self) {
        // A different propagation model or clutter policy also invalidates
        // the coverage and backbone matrices behind a cached pin/ban edit.
        self.portfolios.invalidate();
        self.waev_comparison.invalidate_model_inputs();
        self.profile.generation = self.profile.generation.wrapping_add(1);
        self.profile.job = None;
        self.profile.identity = None;
        self.profile.cancel_height_proposal();
        self.profile.solve_height_identity = None;
        if self.link_inspection.evaluate_link.is_some() {
            self.profile.status =
                "Inputs changed; refresh profile to calculate current inputs".into();
        }
    }
    pub(crate) fn save_link_profile_settings(&mut self) {
        let settings = self.profile.settings;
        self.queue_settings_save(
            crate::app::SettingsSaveKind::LinkProfile,
            &LINK_PROFILE_SETTINGS_SAVE,
            move || crate::config::save_link_profile_settings(settings),
        );
    }
    /// Cancels the running profile build. Bumping the generation makes any late reply stale.
    pub(crate) fn cancel_link_profile(&mut self) {
        if let Some(job) = &mut self.profile.job {
            job.cancel();
        }
        self.profile.generation = self.profile.generation.wrapping_add(1);
        self.profile.status = "Preparation canceled; refresh to retry".into();
    }
    /// Per-frame check of the profile job. Accepts a result only if the link's current inputs
    /// still match the job's identity and generation; otherwise the prior snapshot stays
    /// read-only and the status asks for a refresh.
    pub(super) fn poll_link_profile(&mut self) {
        let Some((source_id, target_id, _)) = self.link_inspection.evaluate_link.as_ref() else {
            self.profile.job = None;
            return;
        };
        let Some(identity) = self.point_profile_identity(*source_id, *target_id) else {
            self.profile.job = None;
            self.profile.status =
                "Invalid profile inputs; correct the endpoints or radio settings and refresh"
                    .into();
            return;
        };
        if self.profile.identity.as_ref() != Some(&identity) {
            self.profile.job = None;
            // Retained results are explicitly old, never silently replaced by
            // arrivals from a cache or a different document.
            if self.profile.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.input.source.id == identity.source.id
                    && snapshot.input.target.id == identity.target.id
            }) {
                self.profile.status =
                    "Inputs changed; prior result is read-only. Refresh profile".into();
            }
            return;
        }
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity,
            generation: self.profile.generation,
        };
        if let Some(job) = &mut self.profile.job
            && let Some(result) = job.poll(&token)
        {
            match result {
                Ok(snapshot) => {
                    self.profile.status = crate::app::ui::link_profile::inputs::surface_summary(
                        &snapshot.evaluation.surface_status,
                    )
                    .text;
                    self.profile.failed = false;
                    self.link_inspection.evaluate_link = Some((
                        snapshot.input.source.id,
                        snapshot.input.target.id,
                        Some(snapshot.evaluation.clone()),
                    ));
                    self.profile.snapshot = Some(snapshot);
                    self.profile.accepted_token = Some(token.clone());
                }
                Err(error) => {
                    self.profile.failed = true;
                    self.profile.status = error;
                }
            }
        }
    }

    /// Starts a height solve on a worker for the displayed profile. Silently does nothing
    /// unless that profile is current and fully built, and a fade-margin target also needs a
    /// valid forward budget.
    pub(crate) fn start_solve_height(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        let Some(identity) = self.point_profile_identity(source_id, target_id) else {
            return;
        };
        if self.profile.identity.as_ref() != Some(&identity)
            || self
                .profile
                .job
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        {
            return;
        }
        let token = crate::app::link_profile_jobs::ProfileJobToken {
            identity: identity.clone(),
            generation: self.profile.generation,
        };
        if self.profile.accepted_token.as_ref() != Some(&token) {
            return;
        }
        let Some(snapshot) = self.profile.snapshot.clone() else {
            return;
        };
        let params = self.profile.current_height_params();
        if self.profile.solve_height_state.target_mode != 0 && snapshot.budgets[0].is_err() {
            return;
        }
        self.profile.cancel_height_proposal();
        let request = crate::app::link_profile_jobs::HeightSolveRequest {
            token: crate::app::link_profile_jobs::ProfileJobToken {
                identity: identity.clone(),
                generation: self.profile.generation,
            },
            snapshot,
            params,
        };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_request = request.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.profile.height_solve_request = Some(request);
        self.profile.solve_height_identity = Some(identity);
        self.profile.height_proposal_rx = Some(rx);
        std::thread::spawn(move || {
            let result =
                crate::app::link_profile_jobs::build_height_proposal(worker_request, worker_cancel);
            let _ = tx.send(result);
        });
        self.profile.solve_height_state.running = true;
        self.profile.solve_height_state.applied = false;
        self.profile.solve_height_state.cancel = cancel;
        self.profile.solve_height_state.active_link = Some((source_id, target_id));
    }
    /// Cancels the height solve if the link inputs, profile generation or solver parameters
    /// changed since it was requested, and otherwise collects a finished solve's result. Call
    /// every frame.
    pub(crate) fn invalidate_stale_height_solve(&mut self) {
        let params = self.profile.current_height_params();
        let stale = self
            .profile
            .height_solve_request
            .as_ref()
            .is_some_and(|request| {
                let Some(identity) = self.point_profile_identity(
                    request.token.identity.source.id,
                    request.token.identity.target.id,
                ) else {
                    return true;
                };
                !crate::app::link_profile_jobs::solve_request_matches(
                    request,
                    &crate::app::link_profile_jobs::ProfileJobToken {
                        identity,
                        generation: self.profile.generation,
                    },
                    params,
                ) || self
                    .profile
                    .job
                    .as_ref()
                    .is_some_and(|job| !job.is_finished())
            });
        if stale {
            let was_searching = self.profile.solve_height_state.running;
            self.profile.cancel_height_proposal();
            if was_searching {
                self.profile.solve_height_state.search_status =
                    Some("Height search canceled because its inputs changed.".into());
            }
        }
        let completion =
            self.profile
                .height_proposal_rx
                .as_ref()
                .and_then(|rx| match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err("Height search worker stopped".into()))
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                });
        if let Some(result) = completion {
            self.profile.height_proposal_rx = None;
            self.profile.solve_height_state.running = false;
            match result {
                Ok(proposal) => {
                    self.profile.solve_height_state.result = Some(proposal.result.clone());
                    self.profile.height_proposal = Some(proposal);
                }
                Err(error) => {
                    self.profile.solve_height_state.search_status =
                        Some(format!("Height search failed. {error}"));
                }
            }
        }
    }

    /// Applies the proposed antenna heights for this link to the network as one undo step, then
    /// recalculates. Does nothing if the proposal is stale, unsolved, or for another link. The
    /// height arguments are unused; the edits come from the stored proposal.
    pub(crate) fn apply_solved_heights(
        &mut self,
        ctx: &eframe::egui::Context,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
        _solved_tx_height: f64,
        _solved_rx_height: f64,
        _endpoints: crate::app::solve_height::SolveHeightEndpoints,
    ) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        self.invalidate_stale_height_solve();
        let Some(proposal) = self.profile.height_proposal.as_ref() else {
            return;
        };
        if !proposal.result.solved
            || proposal.request.snapshot.input.source.id != source_id
            || proposal.request.snapshot.input.target.id != target_id
        {
            return;
        }
        let mut pairs = proposal.network_edits(&self.mesh);

        if pairs.is_empty() {
            return;
        }

        for (_, after) in &pairs {
            self.mesh.update_node(after.id, after.clone());
        }

        if pairs.len() == 1 {
            let (before, after) = pairs.remove(0);
            self.push_command(crate::app::NetworkCommand::NodeEdited { before, after });
        } else {
            self.push_command(crate::app::NetworkCommand::MultipleNodesEdited(pairs));
        }

        self.save_network();
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
        self.request_link_profile(source_id, target_id);
        self.profile.solve_height_state.applied = true;
    }

    /// Restarts the ruler's elevation profile on a worker. The revision tags the reply so a
    /// profile for points the user has since moved is dropped. Needs at least two points.
    pub(crate) fn refresh_ruler_profile(&mut self, ctx: &egui::Context) {
        self.ruler.profile_revision = self.ruler.profile_revision.wrapping_add(1);
        self.ruler.profile = None;
        self.ruler.profile_pending_revision =
            (self.ruler.points.len() >= 2).then_some(self.ruler.profile_revision);
        if let Some(cancel) = self.ruler.profile_cancel.as_ref() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.start_ruler_profile_if_ready(ctx);
    }

    pub(super) fn start_ruler_profile_if_ready(&mut self, ctx: &egui::Context) {
        let Some(revision) = self.ruler.profile_pending_revision else {
            return;
        };
        if self.ruler.profile_rx.is_some() {
            return;
        }
        let points = self.ruler.points.clone();
        let terrain_manager = self.terrain_manager.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.ruler.profile_cancel = Some(cancel.clone());
        self.ruler.profile_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let profile = sample_ruler_profile(&points, &terrain_manager, &cancel);
            let _ = tx.send((revision, profile));
            ctx.request_repaint();
        });
    }

    /// Starts a worker computing the details panel's extras for the selected link (ray angle,
    /// terrain source summary, land-cover loss). Skipped while one is pending for the same pair
    /// or the current result already matches the inputs. No reply is sent if the profile fails.
    pub(crate) fn request_selected_link_details(
        &mut self,
        source_id: crate::graph::models::NodeId,
        target_id: crate::graph::models::NodeId,
    ) {
        if self.link_inspection.selected_link_details_pending == Some((source_id, target_id))
            || self
                .link_inspection
                .selected_link_details
                .as_ref()
                .is_some_and(|details| {
                    details.source_id == source_id
                        && details.target_id == target_id
                        && details.propagation == self.radio_settings.propagation_settings
                        && details.document_epoch == self.network_document.epoch
                        && details.authored_revision == self.network_document.revision
                })
        {
            return;
        }
        let Some(source) = self.mesh.resolve_node(source_id) else {
            return;
        };
        let Some(target) = self.mesh.resolve_node(target_id) else {
            return;
        };
        let Some(frequency_mhz) = source.radio.pair_mhz(target.radio, self.mesh.frequency_mhz)
        else {
            return;
        };
        let terrain_manager = self.terrain_manager.clone();
        let land_cover_manager = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.link_inspection.selected_link_details_pending = Some((source_id, target_id));
        self.link_inspection.selected_link_details_rx = Some(rx);
        let propagation = self.radio_settings.propagation_settings.clone();
        let document_epoch = self.network_document.epoch;
        let authored_revision = self.network_document.revision;
        std::thread::spawn(move || {
            if let Some(evaluation) = crate::link_eval::evaluate_link_profile_with_settings(
                &source,
                &target,
                frequency_mhz,
                &terrain_manager,
                &land_cover_manager,
                &land_cover_config,
                &propagation,
            ) {
                let _ = tx.send(crate::app::SelectedLinkDetails {
                    geometric_ray_elevation_deg: evaluation.geometric_ray_elevation_deg(),
                    propagation,
                    document_epoch,
                    authored_revision,
                    source_id,
                    target_id,
                    terrain_source_summary: evaluation.terrain_source_summary,
                    land_cover_loss_db: evaluation.landcover_loss_db,
                });
            }
        });
    }
}

impl crate::app::state::LinkProfile {
    /// Cancels any running height solve and discards its proposal and request.
    pub(crate) fn cancel_height_proposal(&mut self) {
        self.solve_height_state.cancel();
        self.solve_height_state.search_status = None;
        self.solve_height_state.result = None;
        self.height_proposal = None;
        self.height_proposal_rx = None;
        self.height_solve_request = None;
        self.solve_height_identity = None;
    }

    /// Solver parameters from the height-solve UI state. The noise reference comes from the
    /// forward direction's budget and falls back to 0 dBm when none exists.
    pub(super) fn current_height_params(&self) -> crate::solve_height::SolveHeightParams {
        let reference = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.budgets[0].as_ref().ok())
            .map(|direction| direction.budget.reference_level_dbm)
            .unwrap_or(0.);
        crate::solve_height::SolveHeightParams {
            endpoints: self.solve_height_state.endpoints,
            target: if self.solve_height_state.target_mode == 0 {
                crate::solve_height::SolveHeightTarget::Fresnel60
            } else {
                crate::solve_height::SolveHeightTarget::FadeMargin(
                    self.solve_height_state.target_fade_margin_db,
                )
            },
            max_height_m: self.solve_height_state.max_height_m,
            effective_noise_or_sens: reference,
        }
    }
}
