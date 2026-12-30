use super::*;

impl RidgeCastApp {
    /// Spawns a background thread to recalculate RF links between nodes.
    /// If `target_node` is provided, only links connected to that node are recalculated.
    pub(crate) fn trigger_recalculation(
        &mut self,
        ctx: &egui::Context,
        target_node: Option<crate::graph::models::NodeId>,
    ) {
        // Moving a tower also moves the antennas of its other radios.
        let target_node = target_node.filter(|&id| {
            self.mesh
                .get_node(id)
                .is_none_or(|n| n.radio.site.is_none())
        });
        self.start_link_solve(ctx, target_node, None);
    }

    /// Solves the opened network's links, reusing the links saved with it when
    /// they were computed for exactly the inputs the network has now.
    pub(crate) fn recalculate_opened_network(&mut self, ctx: &egui::Context) {
        let saved = self
            .mesh
            .network_link_cache
            .as_ref()
            .map(|cache| crate::link_solve::SavedLinks {
                inputs: cache.inputs.clone(),
                links: Vec::new(),
                cache: Some(cache.clone()),
            })
            .or_else(|| {
                self.mesh
                    .links_inputs
                    .clone()
                    .map(|inputs| crate::link_solve::SavedLinks {
                        inputs,
                        links: self.mesh.links().cloned().collect(),
                        cache: None,
                    })
            });
        self.start_link_solve(ctx, None, saved);
    }

    /// Starts the link solver on a worker, canceling any run still in flight. With a
    /// `target_node` only that node's links are cleared and re-solved; otherwise all links are.
    /// `saved_links` lets the solver reuse stored links whose inputs are unchanged.
    fn start_link_solve(
        &mut self,
        ctx: &egui::Context,
        target_node: Option<crate::graph::models::NodeId>,
        saved_links: Option<crate::link_solve::SavedLinks>,
    ) {
        if self.local_data.workspace_restore_pending() {
            self.link_run.cancel = None;
            if let Some(receiver) = self.link_run.rx.take() {
                rayon::spawn(move || drop(receiver));
            }
            self.link_run.is_calculating = false;
            self.link_run.start_time = None;
            self.link_run.status = "Waiting for project land-cover sources…".into();
            self.node_work.retire_links();
            self.link_inspection.preview_link_eval = None;
            self.invalidate_node_health();
            return;
        }
        // A canceled run may have removed links that its replacement, scoped
        // to another node, never puts back. A whole-network run puts back all.
        self.link_run.links_superseded = target_node.is_some()
            && (self.link_run.links_superseded
                || self.link_run.is_calculating
                || self.mesh.links_inputs.is_none());
        // An RF edit may start link work while a calibration window is open.
        // Discard the contended measurement rather than publishing its rates.
        if self.performance.is_running() {
            self.performance.cancel();
        }
        self.invalidate_node_health();
        self.calculations_stopped = false;
        self.node_work.retire_links();
        // RF parameter edits reach the preview link only through here; its own
        // key covers node moves but not changes to power, height or antenna.
        self.link_inspection.preview_link_eval = None;

        if let Some(ref t) = target_node {
            self.mesh.remove_links_for_node(*t);
        } else {
            self.mesh.clear_links();
        }

        if saved_links.is_none()
            && self.recheck_before_offline_run(
                ctx,
                crate::app::task_readiness::OfflineCalculation::Links {
                    target: target_node,
                    superseded: self.link_run.links_superseded,
                },
            )
        {
            // No solver owns the edited graph while the user considers gaps.
            // Disconnect queued old messages and retire the obsolete noise
            // snapshot so its population revision cannot retrigger this check.
            self.link_run.cancel = None;
            let receiver = self.link_run.rx.take();
            let noise = std::mem::take(&mut self.link_run.ambient_noise_results);
            let cache = self.mesh.network_link_cache.take();
            if cache.is_some() {
                self.document_save.note_link_cache_change();
            }
            rayon::spawn(move || drop((receiver, noise, cache)));
            self.link_run.is_calculating = false;
            self.link_run.links_superseded = true;
            self.link_run.start_time = None;
            self.link_run.status = "Waiting for offline link data…".into();
            self.graph_display.centrality_cache.clear();
            self.graph_display.node_sort_scores.invalidate();
            return;
        }
        self.launch_link_worker(ctx, target_node, saved_links);
    }

    /// Dispatch only after invalidation and any required cold check. A resumed
    /// targeted run must retain the supersession decision made before waiting.
    pub(crate) fn launch_link_worker(
        &mut self,
        ctx: &egui::Context,
        target_node: Option<crate::graph::models::NodeId>,
        saved_links: Option<crate::link_solve::SavedLinks>,
    ) {
        // A benchmark can start while a deferred run waits for offline data.
        self.performance.cancel();
        self.link_run.is_calculating = true;
        self.link_run.progress = 0.0;
        self.link_run.start_time = Some(std::time::Instant::now());
        self.link_run.status = "Finding possible links...".to_string();
        self.link_run.link_lidar_storage = std::sync::Arc::new(std::sync::Mutex::new(None));
        self.link_run.link_phases = crate::app::calc_phases::PhaseTracker::links();
        let cancel = LinkCalculationCancel::new();
        let calc_cancel = cancel.solve.clone();
        let download_cancel = cancel.downloads.clone();
        self.link_run.cancel = Some(cancel);

        let (tx, rx) = std::sync::mpsc::channel();
        self.link_run.rx = Some(rx);
        let tm = self.terrain_manager.clone();
        let lcm = self.land_cover_manager.clone();
        let pop_mgr = self.population_manager.clone();
        let lcc = self.land_cover_config.clone();
        let link_lidar_storage = self.link_run.link_lidar_storage.clone();
        let snr_marginal = self.mesh.config.snr_color_marginal;
        let nodes: Vec<_> = self
            .mesh
            .nodes()
            .filter(|n| n.enabled)
            .filter_map(|n| self.mesh.resolve_node(n.id))
            .collect();
        let target = target_node;
        let global_freq = self.mesh.frequency_mhz;
        let ambient_noise_config = self.mesh.config.ambient_noise.clone();
        // Captured before sampling, not after: a tile that lands mid-pass may
        // have reached some nodes and missed others, and recording the later
        // revision would mark that mixed result as current.
        let population_data_revision = self.population_manager.data_revision();
        let propagation_status = format!(
            "Evaluating terrain and {} model...",
            self.radio_settings
                .propagation_settings
                .model
                .coverage_model()
                .label()
        );

        let solve = crate::link_solve::LinkSolve {
            cache: Some(Arc::new(crate::engine::link_cache::LinkCache::new(
                &self.active_cache_root,
            ))),
            nodes,
            target,
            frequency_mhz: global_freq,
            snr_marginal_db: snr_marginal,
            ambient_noise: ambient_noise_config,
            propagation: self.radio_settings.propagation_settings.clone(),
            land_cover_config: lcc,
            terrain: tm,
            land_cover: lcm,
            population: pop_mgr,
            lidar_storage: link_lidar_storage,
            population_data_revision,
            propagation_status,
            cancel: Some(calc_cancel),
            saved_links,
        };
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_task_cancellation(download_cancel, || {
                solve.run(tx, wake);
            });
        });
    }

    /// Schedules one versioned coverage run on a dedicated worker thread.
    ///
    /// The worker is the sole owner of propagation, terrain sampling, LiDAR
    /// planning, and result assembly. It publishes small batches through the
    /// bounded coverage channel; the UI consumes those batches incrementally.
    /// Starting a newer version cancels stale profile work directly. LiDAR
    /// acquisition deliberately continues: tiles are shared cache entries and
    /// a deselected node's download is useful to a later selection.
    ///
    /// `nodes` is a resolved snapshot so the worker never borrows mutable app
    /// state. Results from superseded versions are discarded both before
    /// publication and by the UI receiver.
    pub(super) fn trigger_coverage_calculation(
        &mut self,
        ctx: &egui::Context,
        nodes: Vec<ResolvedNodeProfile>,
        is_preview: bool,
        target_nodes: Option<std::collections::HashSet<crate::graph::models::NodeId>>,
        policy: CoverageRunPolicy,
        study_output: Option<HeightStudyRun>,
    ) {
        if study_output.is_none() && self.local_data.workspace_restore_pending() {
            self.coverage_run.is_calculating_coverage = false;
            self.coverage_run.start_time = None;
            self.coverage_run.phases = Default::default();
            return;
        }
        if self.performance.is_running() {
            self.coverage_run.is_calculating_coverage = false;
            self.coverage_run.pending_coverage_request = None;
            self.error_dialog = Some(
                "Finish or cancel the application benchmark before calculating coverage.".into(),
            );
            return;
        }
        // A preview is fast and re-fired constantly while panning; marking
        // nodes busy for it would leave the map permanently spinning.
        let is_study = study_output.is_some();
        if !is_study {
            self.calculations_stopped = false;
            if is_preview {
                self.coverage_run.phases = Default::default();
            } else {
                self.coverage_run.phases = crate::app::calc_phases::PhaseTracker::coverage();
                self.coverage_run.lidar_storage = std::sync::Arc::new(std::sync::Mutex::new(None));
            }
        }
        let io_tx = if is_study { None } else { self.io_tx.clone() };
        let study_budget = study_output.as_ref().map(|study| study.budget.clone());
        let tx = study_output.as_ref().map_or_else(
            || self.coverage_run.tx.clone(),
            |study| study.output.clone(),
        );
        let tm = self.terrain_manager.clone();
        let lcm = self.land_cover_manager.clone();
        let lcc = study_output.as_ref().map_or_else(
            || self.land_cover_config.clone(),
            |study| study.settings.land_cover.clone(),
        );
        let coverage_lidar_storage = if is_study {
            std::sync::Arc::new(std::sync::Mutex::new(None))
        } else {
            self.coverage_run.lidar_storage.clone()
        };
        let cache_mgr = self.coverage_display.cache_mgr.clone();
        let angular_res = study_output
            .as_ref()
            .map_or(self.coverage_settings.angular_resolution_deg, |study| {
                study.settings.angular_resolution_deg
            });
        let visible_bounds = self.visible_bounds;
        let test_node = study_output.as_ref().map_or_else(
            || self.coverage_settings.test_node.resolve(None),
            |study| study.receiver.clone(),
        );
        let mode = if let Some(study) = study_output.as_ref() {
            if study.two_way {
                crate::app::CoverageMode::TwoWayCoverage
            } else {
                crate::app::CoverageMode::TxCoverage
            }
        } else {
            self.coverage_settings.mode
        };
        let freq_mhz = study_output
            .as_ref()
            .map_or(self.mesh.frequency_mhz, |study| {
                study.settings.frequency_mhz
            });
        let snr_threshold = study_output
            .as_ref()
            .map_or(self.global_snr_threshold, |study| study.snr_threshold_db);
        let study_palette = study_output.as_ref().map(|study| study.snr_palette);
        // A study has its own channel and cancel flag, so it sits outside the app's version
        // numbering and always uses 1.
        let version = if is_study {
            1
        } else {
            self.coverage_run.active_coverage_version
        };
        let propagation_settings = study_output
            .as_ref()
            .map_or_else(crate::engine::propagation::settings, |study| {
                study.settings.propagation.clone()
            });
        let gpu_enabled = study_output
            .as_ref()
            .map_or(self.use_gpu_acceleration, |study| {
                study.settings.gpu_acceleration
            });
        let cancel_flag = study_output.as_ref().map_or_else(
            || self.coverage_run.cancel_flag.clone(),
            |study| study.cancel.clone(),
        );
        let merge_mode = if is_study {
            CoverageMergeMode::MaxFadeMargin
        } else if target_nodes.is_some()
            && self.coverage_settings.merge_mode == CoverageMergeMode::UniqueCoverage
        {
            CoverageMergeMode::UniqueCoverage
        } else if self.coverage_settings.all_sites {
            let authored = self.coverage_settings.merge_mode;
            if nodes.len() >= 2
                && matches!(
                    authored,
                    CoverageMergeMode::BestUnit | CoverageMergeMode::Redundancy
                )
            {
                authored
            } else {
                CoverageMergeMode::MaxFadeMargin
            }
        } else {
            self.effective_coverage_merge_mode()
        };
        // Owned copy: the coloring pass runs on the worker thread and must not borrow app state.
        let best_unit_palette = self.active_best_unit_palette();
        let snr_good = study_palette.map_or(self.mesh.config.snr_color_good, |palette| palette[0]);
        let snr_fair = study_palette.map_or(self.mesh.config.snr_color_fair, |palette| palette[1]);
        let snr_marginal =
            study_palette.map_or(self.mesh.config.snr_color_marginal, |palette| palette[2]);
        let global_resolution_m = study_output
            .as_ref()
            .map_or(self.coverage_settings.hex_resolution_m, |study| {
                study.settings.hex_resolution_m
            });
        let global_range_m = study_output
            .as_ref()
            .map_or(self.coverage_settings.range_m, |study| {
                study.settings.range_m
            });
        let algorithm = study_output
            .as_ref()
            .map_or(self.coverage_settings.algorithm, |study| {
                study.settings.algorithm
            });
        let gpu_engine = self.gpu_engine.clone();
        let best_unit_threshold = self.mesh.config.best_unit_threshold;
        let ambient_noise_config = study_output.map_or_else(
            || self.mesh.config.ambient_noise.clone(),
            |study| study.ambient_noise,
        );

        let terrain_retry_targets = target_nodes.clone();
        let mut run = crate::coverage_run::CoverageRun {
            shared_surface_context: Default::default(),
            nodes,
            is_preview,
            target_nodes,
            policy,
            test_node,
            mode,
            merge_mode,
            algorithm,
            frequency_mhz: freq_mhz,
            snr_threshold,
            best_unit_threshold,
            snr_good,
            snr_fair,
            snr_marginal,
            smooth_coverage_colors: self.mesh.config.smooth_coverage_colors,
            hex_resolution_m: global_resolution_m,
            range_m: global_range_m,
            angular_resolution_deg: angular_res,
            visible_bounds,
            best_unit_palette,
            land_cover_config: lcc,
            propagation: propagation_settings,
            ambient_noise: ambient_noise_config,
            terrain: tm,
            land_cover: lcm,
            cache: cache_mgr,
            gpu: gpu_engine,
            use_gpu_acceleration: gpu_enabled,
            lidar_storage: coverage_lidar_storage,
            cancel_flag,
            version,
            is_height_study: is_study,
            study_budget,
            // The dialog that asks whether to spend the terrain budget is a UI
            // concern, so the run reports the estimate and this turns it into the
            // message the frame loop already knows how to show.
            on_budget_exceeded: io_tx
                .clone()
                .map(|io_tx| -> crate::coverage_run::BudgetCallback {
                    Box::new(move |estimate, nodes| {
                        let _ = io_tx.send(crate::app::IoMessage::CoverageBudgetExceeded(
                            version,
                            crate::app::PendingCoverageRequest {
                                nodes: nodes.to_vec(),
                                estimate: *estimate,
                            },
                        ));
                    })
                }),
            on_missing_terrain: io_tx.map(|io_tx| -> crate::coverage_run::MissingTerrainCallback {
                Box::new(move |notice, nodes| {
                    let _ = io_tx.send(crate::app::IoMessage::CoverageTerrainMissing(
                        version,
                        crate::app::ui::coverage_terrain::PendingCoverageTerrainRequest {
                            nodes: nodes.to_vec(),
                            target_nodes: terrain_retry_targets,
                            notice,
                            dont_ask_again: false,
                        },
                    ));
                })
            }),
        };
        if !is_study {
            self.coverage_run.adaptive.pass = None;
            let radius_bounds_m = run.map_cell_radius_bounds_m();
            if let Some(bounds_m) = &radius_bounds_m {
                use crate::app::coverage_workspace::{whole_hex_radius, whole_hex_radius_bounds};
                let units = self.unit_system;
                let bounds = whole_hex_radius_bounds(units, bounds_m);
                let radius = whole_hex_radius(units, &bounds, run.hex_resolution_m);
                run.hex_resolution_m = units.meters_from_short_unit(f64::from(radius));
                if self.coverage_run.adaptive.expansions == 0 {
                    self.coverage_settings.hex_resolution_m = run.hex_resolution_m;
                    self.mesh.config.coverage_hex_resolution_m = run.hex_resolution_m;
                }
            }
            self.coverage_run.request_preview = is_preview;
            self.coverage_run.backend = run.backend(false);
            self.coverage_run.run_algorithm = self.coverage_run.backend.algorithm(run.algorithm);
            self.coverage_display.pending_coverage_visual_style = Some(
                crate::app::coverage_visual::CoverageVisualStyle::from_run(&run),
            );
            if !is_preview {
                self.coverage_display
                    .rf_3d_publication
                    .start(self.network_document.epoch, &run);
            }
            self.coverage_reports.coverage_started(
                &run,
                radius_bounds_m,
                self.coverage_settings.all_sites,
                self.coverage_settings.test_node
                    != crate::coverage_workspace::default_coverage_test_node(),
            );
        }
        let probe = if !is_study
            && !is_preview
            && self.adaptive_coverage_enabled()
            && self.coverage_run.adaptive.expansions
                < super::coverage::MAX_ADAPTIVE_COVERAGE_EXPANSIONS
        {
            let (sender, saturated) = std::sync::mpsc::channel();
            self.coverage_run.adaptive.pass = Some(crate::app::state::AdaptiveCoveragePass {
                nodes: run.nodes.clone(),
                default_range_m: run.range_m,
                targets: run.target_nodes.clone(),
                saturated,
            });
            Some(sender)
        } else {
            None
        };
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || run.run_with_range_probe(tx, wake, probe));
    }

    /// Starts the Site Finder task, scanning the visible area of the map or a given list of points.
    ///
    /// `resolution_override` sets the scan's cell size without touching the
    /// Evaluation Resolution slider — recursion/subdivide scans use it so
    /// refining doesn't silently drag the user's setting down.
    pub(crate) fn start_site_finder(
        &mut self,
        ctx: &egui::Context,
        requested_mode: crate::engine::site_finder::SiteScanMode,
        points: Option<Vec<(f64, f64)>>,
        resolution_override: Option<f64>,
    ) {
        let blocker = if points.is_some() {
            self.site_finder_refinement_blocker()
        } else {
            self.site_finder_scan_blocker()
        };
        if let Some(reason) = blocker {
            self.site_scan.status = reason.into();
            return;
        }
        if points.is_none()
            && resolution_override.is_none()
            && self.recheck_before_offline_run(
                ctx,
                crate::app::task_readiness::OfflineCalculation::SiteFinder(requested_mode),
            )
        {
            return;
        }
        use crate::engine::site_finder::SiteScanMode;
        let snapshot = if points.is_some() {
            let Some(saved) = self.site_scan.completed_assumptions.as_deref() else {
                return;
            };
            saved.clone()
        } else {
            let Some(bounds) = self
                .site_scan
                .site_workbench
                .locked_bounds
                .or(self.visible_bounds)
            else {
                self.site_scan.status = "Choose a search area on the map first.".into();
                return;
            };
            self.current_site_scan_assumptions(bounds, requested_mode.backend_identity())
        };
        if let Err(error) = snapshot.validate() {
            self.site_scan.status = error;
            return;
        }
        if points.is_some()
            && (serde_json::to_value(self.terrain_manager.config())
                .ok()
                .as_ref()
                != Some(&snapshot.terrain_sources)
                || self.land_cover_manager.worldcover_sources()
                    != snapshot.land_cover.worldcover_sources
                || ((snapshot.grade_by_population || snapshot.factor_in_noise)
                    && self.population_manager.sources() != snapshot.population_sources))
        {
            self.site_scan.status = "The configured data sources differ from this saved scan. Restore them or start a new scan before refining.".into();
            return;
        }
        let bounds = snapshot.bounds;
        let mode = match snapshot.scan_mode() {
            Ok(mode) => mode,
            Err(error) => {
                self.site_scan.status = error;
                return;
            }
        };
        if mode == SiteScanMode::Fast
            && let Some(reason) = crate::app::ui::site_finder_window::fast_scan_unavailable_reason(
                &snapshot.propagation,
                &snapshot.radio,
                snapshot.factor_in_noise && snapshot.ambient_noise.atmospheric.is_some(),
                snapshot.target_points.is_some(),
            )
        {
            self.site_scan.status = reason;
            return;
        }
        let use_gpu = snapshot.backend == "gpu";
        let reuse_water = points.is_some();
        let placement = match crate::engine::site_finder::constraints::PlacementInput::capture(
            &self.site_settings.placement,
            &self.vectors.overlays,
        ) {
            Ok(input) => input,
            Err(error) => {
                self.site_scan.status = error;
                return;
            }
        };
        self.site_scan.site_workbench.pending = placement.settings().active().then(|| {
            crate::app::ui::site_finder_window::PendingPlacement {
                input: placement.clone(),
                coverage: if reuse_water {
                    self.site_scan.scan_coverage.clone()
                } else if snapshot.target_points.is_none() {
                    self.site_finder_existing_coverage()
                } else {
                    None
                },
                water: if reuse_water {
                    self.site_scan.water_snapshot.clone()
                } else {
                    Default::default()
                },
            }
        });

        if resolution_override.is_none() {
            self.site_settings.show_resolution_preview = false;
        }
        self.invalidate_site_rankings();
        self.site_scan.suppression_work.cancel();
        self.site_scan.version += 1;
        self.site_scan
            .cancel_flag
            .store(self.site_scan.version, std::sync::atomic::Ordering::SeqCst);
        // A cancelled scan can still have updates queued. Give each scan its
        // own receiver so old results cannot repopulate a newly cleared grid.
        (self.site_scan.tx, self.site_scan.rx) = crate::site_results::latest_channel();
        self.site_scan.scan_is_overlay = points.is_some();
        self.site_display.vector_work.cancel();
        self.site_display.raster_work.cancel();
        self.site_scan.hover_index.invalidate();
        if points.is_none() && self.site_scan.site_workbench.pending.is_none() {
            self.reset_site_water_snapshot();
            self.site_scan.completed_assumptions = None;
            self.site_scan.site_workbench.shortlist.clear();
            self.site_scan.highlighted_site = None;
            self.site_scan.scan_coverage = if snapshot.target_points.is_some() {
                None
            } else {
                self.site_finder_existing_coverage()
            };
            // Fresh top-level scan: the base grid and any refinement overlays
            // from previous scans start over.
            self.site_scan.results = std::sync::Arc::new(Default::default());
            self.site_scan.overlay_results = std::sync::Arc::new(Default::default());
            self.site_scan.overlay_baseline = 0;
            self.site_display.vector_work.cancel();
            self.site_display.raster_work.cancel();
            self.site_display.vector_cache = None;
            self.site_display.raster = None;
            self.site_display.raster_bounds = None;
            self.site_display.raster_multiply_pixels = None;
            self.site_display.render_revision = self.site_display.render_revision.wrapping_add(1);
        } else {
            // Overlay (recursion/subdivide) scan: keep everything; the scan's
            // finished update replaces only what it streams past this point.
            self.site_scan.overlay_baseline = self.site_scan.overlay_results.len();
        }
        self.site_scan.progress = 0.0;
        self.site_scan.status = "Scanning visible area...".to_string();
        self.site_scan.start_time = Some(std::time::Instant::now());

        let tx = self.site_scan.tx.clone();
        let cancel_flag = self.site_scan.cancel_flag.clone();
        let version = self.site_scan.version;
        let tm = self.terrain_manager.clone();
        let gpu_opt = if use_gpu {
            self.gpu_engine.clone()
        } else {
            None
        };
        let global_range_m = snapshot.range_m;
        let frequency_mhz = snapshot.frequency_mhz;
        let snr_good = snapshot.thresholds_db[0];
        let snr_fair = snapshot.thresholds_db[1];
        let snr_marg = snapshot.thresholds_db[2];
        let sf_res = resolution_override.unwrap_or(snapshot.resolution_m);
        self.site_scan.scan_resolution_m = sf_res;

        let existing_coverage = if let Some(pending) = &self.site_scan.site_workbench.pending {
            pending.coverage.clone()
        } else if snapshot.target_points.is_some() {
            None
        } else {
            self.site_scan.scan_coverage.clone()
        };

        // Force-enable the cloned config: clutter_height()/attenuation_rate()
        // return 0 when disabled, and the site finder's land cover opt-ins
        // should work even if the global land cover toggle is off.
        let mut lcc = snapshot.land_cover.clone();
        lcc.enabled = true;

        self.site_scan.scan_assumptions = Some(Arc::new(snapshot.clone()));
        crate::engine::site_finder::run_site_finder(
            bounds,
            points,
            sf_res,
            global_range_m,
            frequency_mhz,
            snr_good,
            snr_fair,
            snr_marg,
            tm,
            gpu_opt,
            tx,
            cancel_flag,
            version,
            existing_coverage,
            self.land_cover_manager.clone(),
            lcc,
            snapshot.use_land_cover_clutter,
            snapshot.sampling,
            if snapshot.grade_by_population && snapshot.target_points.is_none() {
                Some(self.population_manager.clone())
            } else {
                None
            },
            snapshot.factor_in_noise.then(|| {
                crate::engine::site_finder::SiteNoiseModel::new(
                    self.land_cover_manager.clone(),
                    Some(self.population_manager.clone()),
                    snapshot.ambient_noise.clone(),
                    crate::engine::site_finder::ReferenceReceiver {
                        sensitivity_dbm: snapshot.radio.receiver.rx_sensitivity_dbm,
                        noise_equivalent_bandwidth_hz: snapshot
                            .radio
                            .receiver
                            .noise_equivalent_bandwidth_hz,
                        noise_figure_db: Some(snapshot.radio.receiver.receiver_noise_figure_db),
                    },
                )
            }),
            snapshot.water_weight,
            snapshot.coastline_attenuation,
            snapshot.coastline_falloff_m,
            crate::app::repaint_wake(ctx),
            None,
            snapshot.radio.clone(),
            snapshot.propagation.clone(),
            Some(snapshot.clone()),
            Some(
                crate::engine::site_finder::SiteScanPublication::new(
                    self.site_scan.overlay_results.clone(),
                    self.site_scan.overlay_baseline,
                    self.site_scan.scan_is_overlay,
                )
                .with_placement(placement)
                .with_water(
                    self.water_vector.clone(),
                    self.site_scan.site_workbench.pending.as_ref().map_or_else(
                        || self.site_scan.water_snapshot.clone(),
                        |p| p.water.clone(),
                    ),
                    reuse_water,
                ),
            ),
        );
    }
}
