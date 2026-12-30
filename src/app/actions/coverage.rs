use super::*;

pub(super) const MAX_ADAPTIVE_COVERAGE_EXPANSIONS: u8 = 3;

fn expanded_coverage_range(range_m: f64) -> Option<f64> {
    let expanded = (range_m * 1.5).min(*crate::app::units::COVERAGE_RANGE_M.end());
    (range_m.is_finite() && range_m > 0.0 && expanded > range_m).then_some(expanded)
}

impl RidgeCastApp {
    /// Starts a new coverage generation. It cancels obsolete calculation work,
    /// but intentionally leaves shared LiDAR downloads running so their tiles
    /// can warm the cache for the next selection.
    pub(super) fn begin_coverage_run(&mut self) {
        // This is the single coverage generation boundary, including previews
        // and all-sites runs. Revoke an older selected run before advancing it.
        self.task_readiness.supersede_coverage();
        self.coverage_run.canceled = false;
        self.coverage_run.request_preview = false;
        self.coverage_display.population_rx = None;
        self.coverage_run.pending_coverage_request = None;
        self.coverage_run.pending_coverage_terrain = None;
        self.coverage_run.adaptive = Default::default();
        self.coverage_run.node_progress = (0, 0);
        self.coverage_run.active_coverage_version =
            self.coverage_run.active_coverage_version.wrapping_add(1);
        self.coverage_run.cancel_flag.store(
            self.coverage_run.active_coverage_version,
            std::sync::atomic::Ordering::Relaxed,
        );
        // The version bump above is the *only* way a coverage run is
        // superseded, which makes this the one place that can promise a
        // canceled run's badges are retired. The worker cannot do it for
        // itself: it bails out of a dozen places once the flag moves, and every
        // one of those used to leave the nodes it had in flight frozen at
        // whatever percentage they had reached. The new run re-announces its
        // own nodes as queued within a frame or two, so nothing that is still
        // being worked on loses its badge for long.
        self.node_work
            .retire_superseded_coverage(self.coverage_run.active_coverage_version);
    }

    pub(in crate::app) fn adaptive_coverage_enabled(&self) -> bool {
        self.experimental_enabled() && self.interface_preferences.adaptive_coverage_range
    }

    pub(super) fn continue_adaptive_coverage(&mut self, ctx: &egui::Context) {
        let Some(pass) = self.coverage_run.adaptive.pass.take() else {
            return;
        };
        if !self.adaptive_coverage_enabled()
            || pass.default_range_m != self.coverage_settings.range_m
        {
            return;
        }
        let saturated: std::collections::HashSet<_> = pass.saturated.try_iter().collect();
        if saturated.is_empty() {
            return;
        }
        let mut nodes = pass.nodes;
        let mut adaptive = std::mem::take(&mut self.coverage_run.adaptive);
        let mut expanded = false;
        for node in &mut nodes {
            if saturated.contains(&node.id)
                && let Some(range_m) =
                    expanded_coverage_range(node.coverage_range_m.unwrap_or(pass.default_range_m))
            {
                node.coverage_range_m = Some(range_m);
                adaptive.expanded_ranges.insert(node.id, range_m);
                expanded = true;
            }
        }
        if expanded {
            adaptive.expansions += 1;
            self.begin_coverage_run();
            self.coverage_run.has_received_first_chunk_for_version = false;
            self.coverage_run.start_time = Some(std::time::Instant::now());
            self.coverage_run.is_calculating_coverage = true;
            self.coverage_run.adaptive = adaptive;
            self.trigger_coverage_calculation(
                ctx,
                nodes,
                false,
                pass.targets,
                CoverageRunPolicy::Normal,
                None,
            );
        } else {
            self.coverage_run.adaptive = adaptive;
        }
    }

    pub(crate) fn stop_calculations(&mut self) {
        self.task_readiness.cancel_pending();
        if self.link_run.is_calculating {
            self.link_run.cancel = None;
            let receiver = self.link_run.rx.take();
            std::thread::spawn(move || drop(receiver));
            self.link_run.is_calculating = false;
            self.link_run.links_superseded = true;
            self.mesh.links_inputs = None;
            self.node_work.retire_links();
            self.invalidate_node_health();
            self.graph_display.node_sort_scores.invalidate();
        }
        if self.coverage_run.is_calculating_coverage {
            self.begin_coverage_run();
            self.coverage_run.canceled = true;
            self.coverage_run.is_calculating_coverage = false;
            self.coverage_run.start_time = None;
            self.coverage_run.phases = Default::default();
            self.coverage_display.pending_coverage_visual_style = None;
            self.coverage_run.has_received_first_chunk_for_version = false;

            // Unblock old senders and retire any queued or partially published cells off-thread.
            let (sender, receiver) = std::sync::mpsc::sync_channel(COVERAGE_CHANNEL_CAPACITY);
            self.coverage_run.tx = sender;
            let old_receiver = std::mem::replace(&mut self.coverage_run.rx, receiver);
            let pending = self.coverage_run.pending_coverage_update.take();
            self.coverage_display.hover.finish_write();
            let partial = (!self.coverage_display.cache_complete).then(|| {
                self.coverage_display.visual_style = None;
                self.coverage_display.population = None;
                self.coverage_display.population_rx = None;
                self.coverage_display.filter_revision =
                    self.coverage_display.filter_revision.wrapping_add(1);
                (
                    std::mem::take(&mut self.coverage_display.cache),
                    std::mem::take(&mut self.coverage_display.filter_points),
                    self.coverage_display.mesh_cache.take_entry(),
                )
            });
            std::thread::spawn(move || drop((old_receiver, pending, partial)));
        }
        self.amateur.stop_candidate_link_analysis();
        self.calculations_stopped = true;
    }

    /// Initiates a new coverage calculation for all enabled, non-hidden nodes.
    ///
    /// Also starts a worker that scores each node as a Site Finder site (results arrive on
    /// `site_score_rx`), and clears all coverage state when there is nothing to calculate.
    pub(crate) fn trigger_coverage_for_all(&mut self, ctx: &egui::Context) {
        self.packet_delivery.hide_probability_overlay();
        self.coverage_run.has_received_first_chunk_for_version = false;
        self.begin_coverage_run();
        self.coverage_settings.all_sites = true;
        self.clear_node_site_scores();

        // Keep hidden radios off the map. Analysis validates actual contributors
        // against its wider graph and explains when this excludes a required radio.
        let mut nodes_to_calc = Vec::new();
        let mut score_nodes = Vec::new();
        for node in self.mesh.nodes() {
            if node.enabled
                && !node.hidden
                && node.node_type != crate::graph::models::NodeType::Marker
                && let Some(resolved) = self.mesh.resolve_node(node.id)
            {
                let sig = node_site_score_signature(&resolved);
                nodes_to_calc.push(resolved.clone());
                score_nodes.push((node.id, node.lat, node.lon, sig, resolved));
            }
        }

        if !score_nodes.is_empty() {
            let use_population = self.node_icon_view.is_population()
                || (self.site_settings.objective
                    == crate::engine::site_assumptions::SiteScoringObjective::Population
                    && !self.node_icon_view.is_site_finder());
            let settings_hash = self.node_site_score_settings_hash(use_population);
            self.graph_display
                .site_score_cache
                .sync_settings(use_population, settings_hash);
            self.spawn_node_site_score_worker(ctx.clone(), score_nodes, use_population);
        }

        if !nodes_to_calc.is_empty() {
            self.coverage_run.start_time = Some(std::time::Instant::now());
            self.coverage_run.is_calculating_coverage = true;
            self.trigger_coverage_calculation(
                ctx,
                nodes_to_calc,
                false,
                None,
                CoverageRunPolicy::Recompute,
                None,
            );
        } else {
            self.coverage_run.is_calculating_coverage = false;
            // `begin_coverage_run` has already retired the previous run's
            // badges; the link pass owns whatever is left.
            self.coverage_run.phases = Default::default();
            self.coverage_display.cache = std::sync::Arc::new(Vec::new());
            self.coverage_display.population = None;
            self.coverage_display.population_rx = None;
            self.coverage_display.free_space_centers = Default::default();
            std::sync::Arc::make_mut(&mut self.coverage_display.filter_points).clear();
            self.coverage_display.filter_revision =
                self.coverage_display.filter_revision.wrapping_add(1);
            self.coverage_display.cache_complete = true;
            self.coverage_run.display_preview = false;
            self.coverage_display.previous_coverage_cache = std::sync::Arc::new(Vec::new());
            self.coverage_display.previous_coverage_mesh_cache.reset();
            self.coverage_display.mesh_cache.reset();
            self.coverage_display.processed_coverage_cache = None;
            self.coverage_display.rf_3d_publication.clear();
            self.coverage_display.visual_owner_colors = None;
            self.coverage_display.visual_rx = None;
            self.coverage_display.best_unit_node_colors.clear();
            self.coverage_display.best_unit_adjacency.clear();
        }
    }

    /// The environmental-noise sampler every Site Finder score goes through, or
    /// `None` while the feature is off.
    ///
    /// Population is handed over whenever the manager has a tile, independently
    /// of "Grade by Population": that setting weights coverage by who lives
    /// under it, which is a different question from how much noise they make.
    /// Both the sweep and the per-node scores build theirs here so a hover score
    /// cannot disagree with the heatmap it is drawn on.
    pub(crate) fn site_finder_noise_model(
        &self,
    ) -> Option<crate::engine::site_finder::SiteNoiseModel> {
        self.site_settings.factor_in_ambient_noise.then(|| {
            crate::engine::site_finder::SiteNoiseModel::new(
                self.land_cover_manager.clone(),
                Some(self.population_manager.clone()),
                self.mesh.config.ambient_noise.clone(),
                crate::engine::site_finder::ReferenceReceiver::default(),
            )
        })
    }

    pub(in crate::app) fn node_site_score_settings_hash(&self, use_population: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        use_population.hash(&mut h);
        (self.site_settings.water_weight as f64)
            .to_bits()
            .hash(&mut h);
        self.site_settings.coastline_attenuation.hash(&mut h);
        (self.site_settings.water_coastline_distance_km as f64)
            .to_bits()
            .hash(&mut h);
        self.site_settings.factor_in_ambient_noise.hash(&mut h);
        self.coverage_settings.range_m.to_bits().hash(&mut h);
        self.mesh.frequency_mhz.to_bits().hash(&mut h);
        self.terrain_manager.configuration_revision().hash(&mut h);
        self.terrain_manager.terrain_data_version().hash(&mut h);
        if use_population || self.site_settings.factor_in_ambient_noise {
            self.population_manager.data_revision().hash(&mut h);
        }
        if self.site_settings.factor_in_ambient_noise {
            self.land_cover_manager.data_revision().hash(&mut h);
        }
        h.finish()
    }

    /// Asynchronously calculates Site Finder scores for any enabled radio nodes missing from the active mode bucket.
    ///
    /// A no-op while a scoring worker for the same mode is already running; call again once it drains.
    pub(crate) fn maybe_start_missing_node_site_scores(&mut self, ctx: egui::Context) {
        let use_population = self.node_icon_view.is_population();
        let settings_hash = self.node_site_score_settings_hash(use_population);
        let now = std::time::Instant::now();
        if let Some(wait) =
            self.graph_display
                .site_score_cache
                .rescan_wait(use_population, settings_hash, now)
        {
            // Come back to compare signatures once the interval passes, so an edit made
            // meanwhile is still picked up without waiting for the next input event.
            ctx.request_repaint_after(wait);
            return;
        }
        self.graph_display
            .site_score_cache
            .sync_settings(use_population, settings_hash);
        if self.link_run.site_score_rx.is_some()
            && self.graph_display.site_score_cache.active_worker_population == Some(use_population)
        {
            return;
        }
        self.graph_display.site_score_cache.last_scan = Some(now);

        let mut signatures = std::collections::HashMap::new();
        let mut resolved_nodes = Vec::new();
        for node in self.mesh.nodes() {
            if node.enabled
                && !node.hidden
                && node.node_type != crate::graph::models::NodeType::Marker
                && let Some(resolved) = self.mesh.resolve_node(node.id)
            {
                let sig = node_site_score_signature(&resolved);
                signatures.insert(node.id, sig);
                resolved_nodes.push((node.id, node.lat, node.lon, sig, resolved));
            }
        }
        self.graph_display
            .site_score_cache
            .retain_signatures(use_population, &signatures);

        let score_nodes: Vec<_> = resolved_nodes
            .into_iter()
            .filter(|(id, _, _, sig, _)| {
                !self
                    .graph_display
                    .site_score_cache
                    .has_current(use_population, *id, *sig)
            })
            .collect();

        if score_nodes.is_empty() {
            return;
        }

        self.spawn_node_site_score_worker(ctx, score_nodes, use_population);
    }

    pub(crate) fn clear_node_site_scores(&mut self) {
        self.link_run.site_score_rx = None;
        self.graph_display.site_score_cache.clear();
    }

    /// Starts a worker that scores each node as a Site Finder site and sends the results on a
    /// new `site_score_rx`, replacing any previous receiver.
    ///
    /// `use_population` hands the worker the population manager so scores can be graded by who
    /// lives under the coverage. Callers decide it because they differ on when that applies.
    fn spawn_node_site_score_worker(
        &mut self,
        ctx: egui::Context,
        score_nodes: Vec<(u32, f64, f64, u64, ResolvedNodeProfile)>,
        use_population: bool,
    ) {
        self.graph_display.site_score_cache.active_worker_population = Some(use_population);
        let generation = self.graph_display.site_score_cache.generation;
        let (tx, rx) = std::sync::mpsc::channel();
        self.link_run.site_score_rx = Some(rx);
        let terrain = self.terrain_manager.clone();
        let freq = self.mesh.frequency_mhz;
        let range = self.coverage_settings.range_m;
        let pop_mgr = use_population.then(|| self.population_manager.clone());
        let water_weight = self.site_settings.water_weight as f64;
        let coastline_attenuation = self.site_settings.coastline_attenuation;
        let coastline_falloff_m = self.site_settings.water_coastline_distance_km as f64 * 1000.0;
        let noise_model = self.site_finder_noise_model();
        let gpu_opt = if crate::engine::propagation::active_model().coverage_model()
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
        {
            self.gpu_engine.clone()
        } else {
            None
        };
        std::thread::spawn(move || {
            for (id, lat, lon, signature, sys) in score_nodes {
                let calc_range = sys.coverage_range_m.unwrap_or(range);
                // Fixed scoring inputs, not user settings: 2 m receiver height, and 20/10/0 dB
                // SNR bands (good/fair/marginal) so node scores stay comparable.
                let score_breakdown =
                    crate::engine::site_finder::evaluate_site_score_gpu_or_cpu_with_options(
                        lat,
                        lon,
                        calc_range,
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
                if tx
                    .send((generation, use_population, id, signature, score_breakdown))
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });
    }

    /// A display comparison must not replace a completed network baseline
    /// with the smaller row selection being scored as candidates.
    pub(crate) fn trigger_coverage_for_comparison(&mut self, ctx: &egui::Context) {
        let merge = self.effective_coverage_merge_mode();
        let pinned = self
            .current_full_coverage()
            .or_else(|| {
                self.coverage_reports
                    .pending_comparison_source(self.coverage_run.active_coverage_version)
            })
            .and_then(|source| {
                source.comparison_contributors(&self.mesh, merge, &self.selection.selected_nodes)
            });
        if let Some((nodes, all_sites)) = pinned {
            let targets = (merge == CoverageMergeMode::UniqueCoverage)
                .then(|| self.selection.selected_nodes.clone());
            self.coverage_settings.all_sites = all_sites;
            self.begin_coverage_run();
            self.coverage_run.has_received_first_chunk_for_version = false;
            self.coverage_run.start_time = Some(std::time::Instant::now());
            self.coverage_run.is_calculating_coverage = true;
            self.trigger_coverage_calculation(
                ctx,
                nodes,
                false,
                targets,
                CoverageRunPolicy::Normal,
                None,
            );
        } else {
            self.trigger_coverage_for_selection(ctx, false);
        }
    }

    /// Initiates a new coverage calculation for the currently selected nodes.
    ///
    /// Under Unique Coverage with one node selected, every enabled node is calculated so the
    /// selected node's unique share can be measured, and only the selected one is the target.
    /// An empty selection clears coverage unless `is_preview`.
    pub(crate) fn trigger_coverage_for_selection(&mut self, ctx: &egui::Context, is_preview: bool) {
        if !is_preview
            && self.recheck_before_offline_run(
                ctx,
                crate::app::task_readiness::OfflineCalculation::Coverage,
            )
        {
            return;
        }
        self.coverage_run.has_received_first_chunk_for_version = false;
        self.begin_coverage_run();
        self.coverage_settings.all_sites = false;
        let mut nodes_to_calc = Vec::new();
        let mut target_nodes = None;
        if self.effective_coverage_merge_mode() == CoverageMergeMode::UniqueCoverage
            && self.selection.selected_nodes.len() == 1
        {
            target_nodes = Some(self.selection.selected_nodes.clone());
            for node in self.mesh.nodes() {
                if node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(node.id)
                {
                    nodes_to_calc.push(resolved);
                }
            }
        } else {
            // An empty selection means no nodes, not every node: Ctrl+A is how
            // the user asks for the whole network.
            for id in &self.selection.selected_nodes {
                if let Some(node) = self.mesh.get_node(*id)
                    && node.enabled
                    && !node.hidden
                    && node.node_type != crate::graph::models::NodeType::Marker
                    && let Some(resolved) = self.mesh.resolve_node(*id)
                {
                    nodes_to_calc.push(resolved);
                }
            }
        }
        nodes_to_calc.extend(self.selected_ham_coverage_nodes());
        if is_preview
            && let Some(crate::app::DraggingNodeState {
                id: dragging_id, ..
            }) = &self.dragging_node
            && !self.selection.selected_nodes.contains(dragging_id)
            && let Some(node) = self.mesh.get_node(*dragging_id)
            && node.enabled
            && !node.hidden
            && node.node_type != crate::graph::models::NodeType::Marker
            && let Some(resolved) = self.mesh.resolve_node(*dragging_id)
        {
            nodes_to_calc.push(resolved);
        }

        nodes_to_calc.sort_by(|left, right| {
            let priority = |id| {
                self.selection
                    .selected_node_recency
                    .iter()
                    .rposition(|selected_id| *selected_id == id)
            };
            priority(right.id)
                .cmp(&priority(left.id))
                .then_with(|| left.id.cmp(&right.id))
        });

        if !nodes_to_calc.is_empty() {
            self.coverage_run.start_time = Some(std::time::Instant::now());
            self.coverage_run.is_calculating_coverage = true;
            self.trigger_coverage_calculation(
                ctx,
                nodes_to_calc,
                is_preview,
                target_nodes,
                CoverageRunPolicy::Normal,
                None,
            );
        } else {
            self.coverage_run.is_calculating_coverage = false;
            self.coverage_run.phases = Default::default();
            if !is_preview {
                self.coverage_display.cache = std::sync::Arc::new(Vec::new());
                self.coverage_display.population = None;
                self.coverage_display.population_rx = None;
                self.coverage_display.free_space_centers = Default::default();
                std::sync::Arc::make_mut(&mut self.coverage_display.filter_points).clear();
                self.coverage_display.filter_revision =
                    self.coverage_display.filter_revision.wrapping_add(1);
                self.coverage_display.cache_complete = true;
                self.coverage_run.display_preview = false;
                self.coverage_display.previous_coverage_cache = std::sync::Arc::new(Vec::new());
                self.coverage_display.previous_coverage_mesh_cache.reset();
                self.coverage_display.mesh_cache.reset();
                self.coverage_display.processed_coverage_cache = None;
                self.coverage_display.rf_3d_publication.clear();
                self.coverage_display.visual_owner_colors = None;
                self.coverage_display.visual_rx = None;
                self.coverage_display.best_unit_node_colors.clear();
                self.coverage_display.best_unit_adjacency.clear();
            }
        }
    }

    /// Re-run the same selection after enabling an additional terrain dataset.
    pub(crate) fn retry_coverage_with_terrain(
        &mut self,
        ctx: &egui::Context,
        pending: crate::app::ui::coverage_terrain::PendingCoverageTerrainRequest,
    ) {
        let mut adaptive = std::mem::take(&mut self.coverage_run.adaptive);
        adaptive.pass = None;
        self.begin_coverage_run();
        self.coverage_run.adaptive = adaptive;
        self.coverage_run.has_received_first_chunk_for_version = false;
        self.coverage_run.start_time = Some(std::time::Instant::now());
        self.coverage_run.is_calculating_coverage = true;
        self.trigger_coverage_calculation(
            ctx,
            pending.nodes,
            false,
            pending.target_nodes,
            CoverageRunPolicy::Normal,
            None,
        );
    }

    /// Start a coverage run that the user has already confirmed, skipping the
    /// cache pre-flight so an accepted warning is not re-raised.
    pub(crate) fn start_confirmed_coverage(
        &mut self,
        ctx: &egui::Context,
        nodes: Vec<crate::graph::models::ResolvedNodeProfile>,
    ) {
        self.coverage_run.start_time = Some(std::time::Instant::now());
        self.coverage_run.is_calculating_coverage = true;
        let target_nodes = (self.effective_coverage_merge_mode()
            == CoverageMergeMode::UniqueCoverage
            && self.selection.selected_nodes.len() == 1)
            .then(|| self.selection.selected_nodes.clone());
        self.trigger_coverage_calculation(
            ctx,
            nodes,
            false,
            target_nodes,
            CoverageRunPolicy::BudgetConfirmed,
            None,
        );
    }

    /// Runs a height study's coverage for `node` on its own channel, cancel flag and settings,
    /// leaving the app's normal coverage state untouched.
    pub(crate) fn start_height_study_coverage(
        &mut self,
        ctx: &egui::Context,
        node: ResolvedNodeProfile,
        study: HeightStudyRun,
    ) {
        let policy = if study.budget_confirmed {
            CoverageRunPolicy::BudgetConfirmed
        } else {
            CoverageRunPolicy::Normal
        };
        self.trigger_coverage_calculation(ctx, vec![node], false, None, policy, Some(study));
    }

    /// Clamp every node in `nodes` to `radius_m` and recompute coverage.
    ///
    /// Writes an explicit per-node range rather than lowering the global one:
    /// the global default is shared by every node, and shrinking it to fit one
    /// selection would silently shrink the rest of the network too.
    pub(crate) fn shrink_coverage_to_fit(
        &mut self,
        ctx: &egui::Context,
        nodes: &[crate::graph::models::ResolvedNodeProfile],
        radius_m: f64,
    ) {
        let global_range_m = self.coverage_settings.range_m;
        let clamped = |node: &crate::graph::models::ResolvedNodeProfile| {
            let effective = node.coverage_range_m.unwrap_or(global_range_m);
            effective.min(radius_m)
        };

        let ranges: std::collections::HashMap<crate::graph::models::NodeId, f64> =
            nodes.iter().map(|node| (node.id, clamped(node))).collect();
        let ids: Vec<crate::graph::models::NodeId> = nodes.iter().map(|node| node.id).collect();
        self.edit_nodes_in_batch(&ids, |node| {
            if let Some(range_m) = ranges.get(&node.id) {
                node.coverage_range_m = Some(*range_m);
            }
        });

        let resolved: Vec<_> = nodes
            .iter()
            .filter_map(|n| self.mesh.resolve_node(n.id))
            .collect();
        // Ham-license coverage nodes are synthesized rather than stored in the
        // mesh, so they have no profile to clamp; carry them through as-is.
        let mut updated = resolved;
        for node in nodes {
            if self.mesh.get_node(node.id).is_none() {
                let mut synthesized = node.clone();
                synthesized.coverage_range_m = Some(clamped(node));
                updated.push(synthesized);
            }
        }
        updated.sort_by_key(|a| a.id);
        self.start_confirmed_coverage(ctx, updated);
    }
}
