use super::*;

impl CoverageRun {
    /// Nearer centers use a vertex placeholder and cannot establish that a
    /// radio has any modeled coverage away from its own location.
    pub(crate) const MIN_PATH_DISTANCE_M: f64 = 1.0;

    /// The whole run on the calling thread. Returns early without a final update when the run
    /// is cancelled or superseded, or when it stops for the budget callback.
    pub(super) fn run_inner(
        self,
        tx: SyncSender<CoverageUpdate>,
        wake: Wake,
        joint: Option<JointCoveragePass>,
        packet_population: Option<&crate::engine::population::PopulationManager>,
        range_probe: Option<CoverageRangeProbe>,
    ) {
        if self.mode == CoverageMode::TwoWayCoverage {
            crate::two_way_coverage::run_with_range_probe(self, tx, wake, range_probe);
            return;
        }
        if self.nodes.is_empty() {
            return;
        }
        let CoverageGridLimits {
            bounds,
            max_cells,
            min_node_radius_m,
            min_map_radius_m,
        } = self.grid_limits();
        let backend = self.backend(packet_population.is_some());
        let use_gpu_acceleration = matches!(backend, CoverageBackend::GpuPreview);
        // Destructured into the names the calculation uses so it reads as one
        // piece of arithmetic rather than a long chain of field accesses.
        let Self {
            shared_surface_context,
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
            smooth_coverage_colors,
            hex_resolution_m: global_resolution_m,
            range_m: global_range_m,
            angular_resolution_deg: angular_res,
            visible_bounds: _,
            best_unit_palette,
            land_cover_config: lcc,
            propagation: propagation_settings,
            ambient_noise: ambient_noise_config,
            terrain: tm,
            land_cover: lcm,
            cache: cache_mgr,
            gpu: gpu_engine,
            use_gpu_acceleration: _,
            lidar_storage: coverage_lidar_storage,
            cancel_flag,
            version,
            is_height_study: is_study,
            study_budget,
            on_budget_exceeded,
            on_missing_terrain,
        } = self;
        let batch_cell_budget = policy.cell_budget();
        let max_hexes = batch_cell_budget.map_or(max_cells, |cells| cells as f64);
        let use_effective_noise =
            packet_population.is_some() || ambient_noise_config.atmospheric.is_some();
        let _settings_snapshot =
            crate::engine::propagation::enter_settings_snapshot(propagation_settings.clone());
        let algorithm = backend.algorithm(algorithm);

        let _download_trigger = crate::engine::download_tracker::set_download_trigger(
            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
        );
        // Multi-node merge modes judge reachability against their own threshold.
        let snr_threshold = if merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::Redundancy
            || merge_mode == CoverageMergeMode::UniqueCoverage
        {
            best_unit_threshold
        } else {
            snr_threshold
        };
        use rayon::prelude::*;
        use std::collections::HashMap;

        let produce_joint = joint.as_ref().is_some_and(|pass| pass.produce);
        let consume_joint = joint.as_ref().is_some_and(|pass| !pass.produce);

        let start_time = std::time::Instant::now();
        let timing_key = crate::coverage_eta::CoverageTimingKey {
            algorithm,
            model: propagation_settings.model.coverage_model(),
            clutter: lcc.enabled,
            measured_surface: propagation_settings.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
                && propagation_settings.itm_dsm.land_cover_blobs,
        };
        let mut timing_units = 0.0;
        let mut solved_new_coverage = false;
        let mut nodes_solved = 0usize;
        // Previews re-run constantly while panning; only full runs are logged.
        let mut perf = (!is_preview).then(|| {
            let mut record = crate::perf_log::TaskRecord::start("coverage");
            record.set("nodes", nodes.len());
            record.set("mode", format!("{mode:?}"));
            record.set("merge", format!("{merge_mode:?}"));
            record.set("algorithm", format!("{algorithm:?}"));
            record.set("model", propagation_settings.model.coverage_model().label());
            record
        });
        let mut timing_elapsed = std::time::Duration::ZERO;
        let generation = CoverageGeneration {
            current: &cancel_flag,
            version,
        };

        // Where the run as a whole has got to. A preview never reports
        // steps — it is re-fired constantly while panning, and a dialog
        // flickering through six segments per pan is worse than silence.
        let report_phases = |updates: Vec<PhaseUpdate>| {
            if is_preview {
                return;
            }
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: None,
                phases: updates,
            });
        };

        let requested_res_m = global_resolution_m.max(MIN_COVERAGE_HEX_RADIUS_M);

        // A node computes and caches on a grid of its own, sized from
        // nothing but its own range and the requested resolution, and the
        // run merges those onto a grid that may be coarser. Keeping the two
        // apart is what makes a cached node grid survive a change of
        // selection: see `node_grid_resolution_m`.
        //
        // A preview is the exception. It is re-fired on every pan, is
        // clamped to the visible bounds, and is meant to cost almost
        // nothing, so it computes straight onto the merged grid and never
        // touches the cache.
        let node_grid_res = |node: &ResolvedNodeProfile| {
            if batch_cell_budget.is_some() {
                return crate::engine::coverage_cache::NodeGridResolution::from_node_grid(
                    requested_res_m,
                );
            }
            node_grid_resolution_m(
                node.coverage_range_m.unwrap_or(global_range_m),
                requested_res_m,
            )
        };
        let coarsest_node_res = if is_preview {
            0.0
        } else {
            min_node_radius_m.max(requested_res_m)
        };
        let mut hex_res_m = if batch_cell_budget.is_some() {
            requested_res_m
        } else {
            min_map_radius_m.max(requested_res_m)
        };
        let preview_grid = is_preview.then(|| {
            crate::coverage_preview::PreviewGrid::new(bounds, hex_res_m, max_hexes as usize)
        });
        if let Some(grid) = &preview_grid {
            hex_res_m = grid.resolution_m;
        }
        let node_res_for = |node: &ResolvedNodeProfile| -> f64 {
            if is_preview {
                hex_res_m
            } else {
                node_grid_res(node).meters()
            }
        };

        let measured_node_surface_enabled = propagation_settings.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation_settings.itm_dsm.land_cover_blobs;
        let coarse_obstruction_enabled = propagation_settings.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation_settings.itm_dsm.coarse_global_obstruction;
        let shared_surface_context = shared_surface_context.for_run(&nodes, &propagation_settings);
        let data = ServiceData {
            terrain: &tm,
            land_cover: &lcm,
            settings: &propagation_settings,
            noise: &ambient_noise_config,
            range_m: global_range_m,
        };
        let fingerprint_range_for =
            |node: &ResolvedNodeProfile| data.fingerprint_range(node, use_effective_noise);
        let hash_with_fingerprint =
            |node: &ResolvedNodeProfile, surface_revision: u64, data_fingerprint, direction| {
                let data_fingerprint = if batch_cell_budget.is_some() {
                    use sha2::{Digest, Sha256};
                    let mut digest = Sha256::new();
                    digest.update(b"headless-coverage-grid-v1");
                    digest.update(data_fingerprint);
                    digest.finalize().into()
                } else {
                    data_fingerprint
                };
                crate::engine::coverage_cache::CoverageCache::compute_hash(
                    &crate::engine::coverage_cache::CoverageCacheInputs {
                        node,
                        test_node: &test_node,
                        freq_mhz: node.radio.mhz(freq_mhz),
                        range_m: node.coverage_range_m.unwrap_or(global_range_m),
                        // The node's own grid, never the merged one. The type
                        // is what enforces that; see `NodeGridResolution`.
                        res_m: node_grid_res(node),
                        angular_res_deg: angular_res,
                        algo: algorithm,
                        mode: direction,
                        lcc: &lcc,
                        data_fingerprint,
                        surface_revision,
                        propagation_model: propagation_settings.model.coverage_model(),
                        p1812_time_percent: propagation_settings.p1812_time_percent,
                        itm_dsm: &propagation_settings.itm_dsm,
                        itm: &propagation_settings.itm,
                        p1812_complete: propagation_settings.p1812_complete.as_ref(),
                        ambient_noise: &ambient_noise_config,
                    },
                )
            };

        // One inventory read identifies both directions. Packet coverage and
        // coarse obstruction still bypass the ordinary cache.
        let node_data = |node: &ResolvedNodeProfile| {
            if is_preview
                || packet_population.is_some()
                || (coarse_obstruction_enabled && !produce_joint)
            {
                return None;
            }
            crate::engine::coverage_cache::data_fingerprint(
                &tm,
                &lcm,
                node,
                fingerprint_range_for(node),
                || generation.is_current(),
            )
        };
        let key =
            |node: &ResolvedNodeProfile, revision, fingerprint: Option<[u8; 32]>, direction| {
                fingerprint
                    .filter(|_| !coarse_obstruction_enabled)
                    .map(|fp| hash_with_fingerprint(node, revision, fp, direction))
            };

        // Which nodes are already answered, decided before any LiDAR is
        // planned. Planning is expensive even when it downloads nothing —
        // it walks every dataset's EPT hierarchy off disk and stats one
        // file per tile — so a run that needs no surfaces must not pay for
        // it. A categorical-fallback entry must go through preparation when
        // measured surfaces are enabled, so it cannot prevent a LiDAR retry.
        //
        // Empty for a preview, which neither reads nor writes the cache:
        // its cell size follows the visible bounds, so every pan would
        // write an entry under a hash nothing ever asks for again.
        struct PreflightEntry {
            position: usize,
            preflight_fingerprint: Option<[u8; 32]>,
            primary_key: Option<[u8; 32]>,
            secondary_key: Option<[u8; 32]>,
            is_cached: bool,
            surface_fallback: bool,
            surface_revision: u64,
        }

        if !is_preview
            && !consume_joint
            && measured_node_surface_enabled
            && policy == CoverageRunPolicy::Recompute
        {
            crate::engine::itm_dsm::clear_uncovered_surfaces();
        }

        let node_fingerprints = if packet_population.is_some() || coarse_obstruction_enabled {
            vec![None; nodes.len()]
        } else if is_preview || consume_joint {
            Vec::new()
        } else {
            crate::engine::coverage_cache::data_fingerprints(
                &tm,
                &lcm,
                &nodes,
                fingerprint_range_for,
                || cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version,
            )
        };
        if !generation.is_current() {
            return;
        }
        let verify = policy == CoverageRunPolicy::Verify;
        let cache_reader = (!verify
            && packet_population.is_none()
            && !coarse_obstruction_enabled
            && !is_preview
            && !consume_joint
            && policy != CoverageRunPolicy::Recompute)
            .then(|| cache_mgr.lock().ok().map(|mgr| mgr.clone()))
            .flatten();
        if !is_preview && !consume_joint && measured_node_surface_enabled {
            crate::engine::itm_dsm::warm_cached_surface_index();
        }
        let downloads_offline = crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline;
        let preflight_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cached_surface_status = |position, node: &ResolvedNodeProfile| {
            use crate::engine::itm_dsm::CachedNodeSurfaceStatus;
            let site = crate::engine::itm_dsm::Site::new(node);
            if let Some(existing) = shared_surface_context.get(position) {
                let revision = existing.node_revision(&site);
                if revision != 0 {
                    CachedNodeSurfaceStatus::Measured(revision)
                } else if !measured_node_surface_enabled || !existing.node_needs_surface(&site) {
                    CachedNodeSurfaceStatus::NoSurfaceNeeded
                } else {
                    crate::engine::itm_dsm::cached_node_surface_status(
                        &site,
                        &lcm,
                        &propagation_settings,
                        &preflight_cancel,
                    )
                }
            } else if measured_node_surface_enabled {
                crate::engine::itm_dsm::cached_node_surface_status(
                    &site,
                    &lcm,
                    &propagation_settings,
                    &preflight_cancel,
                )
            } else {
                CachedNodeSurfaceStatus::NoSurfaceNeeded
            }
        };
        let preflight: Vec<PreflightEntry> = if consume_joint || is_preview {
            Vec::new()
        } else {
            nodes
                .par_iter()
                .zip(node_fingerprints.par_iter())
                .enumerate()
                .map(|(position, (node, &fingerprint))| {
                    if !generation.is_current() {
                        preflight_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        return PreflightEntry {
                            position,
                            preflight_fingerprint: fingerprint,
                            primary_key: None,
                            secondary_key: None,
                            is_cached: false,
                            surface_fallback: false,
                            surface_revision: 0,
                        };
                    }
                    if verify || policy == CoverageRunPolicy::Recompute {
                        return PreflightEntry {
                            position,
                            preflight_fingerprint: fingerprint,
                            primary_key: None,
                            secondary_key: None,
                            is_cached: false,
                            surface_fallback: false,
                            surface_revision: 0,
                        };
                    }
                    let surface_status = cached_surface_status(position, node);
                    let surface_revision = surface_status.revision();
                    let primary_key = fingerprint
                        .map(|fp| hash_with_fingerprint(node, surface_revision, fp, mode));
                    let secondary_key = if produce_joint {
                        fingerprint.map(|fp| {
                            hash_with_fingerprint(
                                node,
                                surface_revision,
                                fp,
                                CoverageMode::RxCoverage,
                            )
                        })
                    } else {
                        None
                    };
                    let primary_cells =
                        primary_key.and_then(|key| cache_reader.as_ref()?.probe_cache_header(key));
                    let mut is_usable = coverage_preflight_entry_is_usable(
                        primary_cells.is_some(),
                        measured_node_surface_enabled,
                        surface_status,
                        downloads_offline,
                    );
                    if is_usable && produce_joint {
                        let secondary_cells = secondary_key
                            .and_then(|key| cache_reader.as_ref()?.probe_cache_header(key));
                        is_usable = primary_cells.zip(secondary_cells).is_some_and(
                            |(primary_len, secondary_len)| primary_len == secondary_len,
                        );
                    }
                    PreflightEntry {
                        position,
                        preflight_fingerprint: fingerprint,
                        primary_key,
                        secondary_key,
                        is_cached: is_usable,
                        surface_revision,
                        surface_fallback: measured_node_surface_enabled
                            && surface_status.is_fallback_without_surface(),
                    }
                })
                .collect()
        };
        if !generation.is_current() {
            return;
        }

        let mut cached_entries = Vec::new();
        let mut miss_positions = Vec::new();
        for entry in preflight {
            if entry.is_cached {
                cached_entries.push(entry);
            } else {
                miss_positions.push(entry.position);
            }
        }

        // A disk hit needs no decoded terrain. Estimate only actual misses,
        // after preflight header validation, and return the warning to the UI.
        if !is_preview && policy.checks_terrain_budget() && !miss_positions.is_empty() {
            let discs: Vec<_> = miss_positions
                .iter()
                .map(|&position| {
                    let node = &nodes[position];
                    (
                        node.lat,
                        node.lon,
                        node.coverage_range_m.unwrap_or(global_range_m),
                    )
                })
                .collect();
            let estimate = tm.coverage_cache_estimate(&discs, coarse_obstruction_enabled);
            if estimate.exceeds_budget() {
                if let Some(study_budget) = &study_budget {
                    let _ = study_budget.send(estimate);
                    wake.notify();
                }
                if let Some(report) = on_budget_exceeded {
                    report(&estimate, &nodes);
                    wake.notify();
                }
                return;
            }
        }

        // Do not badge coverage-cache hits as waiting. Emit queued states for
        // misses before folding cached hits or starting background preparation.
        if !is_preview {
            for &position in &miss_positions {
                let node = &nodes[position];
                let _ = tx.send(CoverageUpdate {
                    hexes: Vec::new(),
                    grid_resolution_m: None,
                    is_finished: false,
                    solved_new_coverage: false,
                    is_preview,
                    version,
                    processed_units: 0,
                    total_units: nodes.len(),
                    duration_ms: None,
                    outcome: None,
                    timing: None,
                    best_unit_node_colors: None,
                    best_unit_adjacency: None,
                    free_space_centers: None,
                    node_progress: Some((node.id, crate::node_work::NodeWorkStage::Queued, 0.0)),
                    finished_node: None,
                    phases: Vec::new(),
                });
            }
        }

        // The merged grid the run draws. Per-node grids use their own
        // resolution and are converted through `site_finder` directly.
        let hex_to_latlon = |q: i32, r: i32| -> (f64, f64) {
            crate::engine::site_finder::hex_to_latlon_global(q, r, hex_res_m)
        };

        // Colour is calculated once on this worker and baked into each cell.
        // Population classification still uses the same discrete cut points.
        let color_scale = crate::coverage_bands::CoverageColorScale {
            good: snr_good,
            fair: snr_fair,
            marginal: snr_marginal,
            smooth: smooth_coverage_colors,
        };
        use crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
        let snr_color_rgba = |snr_db: f64| color_scale.color_rgba(snr_db, STANDARD_COVERAGE_ALPHA);

        // Global grid map: (q, r) -> (max_snr, best_node_id)
        let mut global_grid: CoverageGrid = HashMap::new();
        let node_positions: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (node.id, position))
            .collect();
        let mut unavailable_cells = std::collections::HashSet::new();
        let mut unavailable_paths = 0;
        let mut surface_fallback_radios = 0;
        let modeled_obstruction_paths = std::sync::atomic::AtomicUsize::new(0);
        let modeled_obstruction_missing_paths = std::sync::atomic::AtomicUsize::new(0);
        let glo_surface_suppressed_paths = std::sync::atomic::AtomicUsize::new(0);
        let mut best_unit_margins = (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::Redundancy
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            .then(HashMap::new);

        // Cells the nodes would reach with nothing in the way. Deduplicated
        // across nodes so overlapping footprints do not count anyone twice,
        // exactly as `global_grid` does for the real result.
        let mut free_space_hexes: std::collections::HashSet<(i32, i32)> =
            std::collections::HashSet::new();

        let mut completed_nodes = 0usize;
        let receiver_noise = CoverageReceiverNoise::default();
        let evaluate_noise_at =
            |freq_mhz: f64, location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
                crate::engine::ambient_noise::calculate_for_receiver(
                    location,
                    freq_mhz,
                    &lcm,
                    packet_population,
                    &ambient_noise_config,
                    Some(&cancel_flag),
                    version,
                )
                .complete_noise_floor_dbm()
            };
        let noise_at =
            |mhz: f64, location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
                // This memo is keyed by location, not band.
                if mhz != freq_mhz {
                    return evaluate_noise_at(mhz, location);
                }
                receiver_noise.get_or_evaluate(location, lcm.data_revision(), || {
                    evaluate_noise_at(freq_mhz, location)
                })
            };

        let fold_params = FoldGridParams {
            test_node: &test_node,
            mode,
            freq_mhz,
            global_range_m,
            hex_res_m,
            snr_marginal,
            snr_threshold,
            is_study,
            retain_paths: joint.is_some(),
            atmospheric_noise: use_effective_noise,
            noise_at: &noise_at,
            is_current: &|| generation.is_current(),
        };

        let mut actual_cached_hits = 0usize;
        let mut failed_cache_positions = HashSet::new();
        if !cached_entries.is_empty()
            && let Some(cache_reader) = &cache_reader
        {
            let mut last_progress_report = std::time::Instant::now();
            let mut last_reported_completed = 0usize;
            for batch in cached_entries.chunks(CACHED_NODE_BATCH_SIZE) {
                if !generation.is_current() {
                    return;
                }
                if fold_params.atmospheric_noise {
                    let expected_per_node = if coarsest_node_res <= hex_res_m + f64::EPSILON {
                        MAX_HEXES_PER_NODE as usize
                    } else {
                        max_hexes as usize
                    };
                    receiver_noise.prepare_for_node(expected_per_node.saturating_add(1));
                }
                let batch_nodes: Vec<ResolvedNodeProfile> = batch
                    .iter()
                    .map(|entry| nodes[entry.position].clone())
                    .collect();
                let folded_batch = batch
                    .par_iter()
                    .map(|entry| {
                        if !generation.is_current() {
                            return None;
                        }
                        let node = &nodes[entry.position];
                        let node_res_m = node_res_for(node);
                        let range_m = node.coverage_range_m.unwrap_or(global_range_m);
                        let primary_key = entry.primary_key?;
                        let snrs = cache_reader.read_cache(primary_key)?;
                        let secondary_snrs = if produce_joint {
                            let sec_key = entry.secondary_key?;
                            let sec = cache_reader.read_cache(sec_key)?;
                            if sec.len() != snrs.len() {
                                return None;
                            }
                            Some(sec)
                        } else {
                            None
                        };
                        let node_grid = NodeHexGrid::build(
                            node.lat,
                            node.lon,
                            range_m,
                            node_res_m,
                            batch_cell_budget,
                            || generation.is_current(),
                        )?;
                        if snrs.len() != node_grid.cells.len() {
                            return None;
                        }
                        let saturated = range_probe.as_ref().is_some_and(|probe| {
                            probe.is_saturated(&snrs, secondary_snrs.as_deref())
                        });
                        let folded = fold_node_grid(
                            entry.position,
                            node,
                            node_res_m,
                            &node_grid,
                            &snrs,
                            secondary_snrs,
                            &fold_params,
                        )?;
                        Some((folded, saturated))
                    })
                    .collect::<Vec<_>>();
                // Recheck terrain and land cover after reading cached cells.
                // The LiDAR surface identity was selected during preflight, before
                // any misses in the same run can prepare overlapping surfaces.
                let live_fingerprints = crate::engine::coverage_cache::data_fingerprints(
                    &tm,
                    &lcm,
                    &batch_nodes,
                    fingerprint_range_for,
                    || generation.is_current(),
                );
                if !generation.is_current() {
                    return;
                }
                for ((entry, folded), live_fp) in
                    batch.iter().zip(folded_batch).zip(live_fingerprints)
                {
                    let fp_matches = entry.preflight_fingerprint.is_some()
                        && live_fp == entry.preflight_fingerprint;
                    if fp_matches && let Some((folded, saturated)) = folded {
                        let node_id = nodes[folded.position].id;
                        if saturated && let Some(probe) = &range_probe {
                            probe.report(node_id);
                        }
                        let node_index = u32::try_from(folded.position).unwrap_or(u32::MAX);
                        for hex in folded.free_space_hexes {
                            free_space_hexes.insert(hex);
                        }
                        for hex in folded.unavailable_candidates {
                            if joint.is_some() {
                                // Internal only. The join turns this into explicit None margins.
                                record_reachable_node(
                                    &mut global_grid,
                                    &mut best_unit_margins,
                                    hex,
                                    node_index,
                                    node_id,
                                    f64::NEG_INFINITY,
                                );
                            }
                            if joint.is_some() || free_space_hexes.contains(&hex) {
                                unavailable_cells.insert(hex);
                                unavailable_paths += 1;
                            }
                        }
                        for (hex, snr) in folded.reachable {
                            if let Some(owner) = global_grid.get_mut(&hex) {
                                *owner = preferred_coverage_owner(
                                    *owner,
                                    (snr as f64, node_id),
                                    &node_positions,
                                );
                            }
                            record_reachable_node(
                                &mut global_grid,
                                &mut best_unit_margins,
                                hex,
                                node_index,
                                node_id,
                                snr as f64,
                            );
                        }
                        if let (Some(pass), Some(secondary)) = (&joint, folded.secondary_snrs) {
                            pass.results.record_data(
                                folded.position,
                                entry.preflight_fingerprint,
                                live_fp,
                                entry.surface_revision,
                            );
                            pass.results
                                .publish(folded.position, secondary, &generation);
                        }
                        if entry.surface_fallback {
                            surface_fallback_radios += 1;
                        }
                        completed_nodes += 1;
                        actual_cached_hits += 1;
                    } else {
                        failed_cache_positions.insert(entry.position);
                        miss_positions.push(entry.position);
                    }
                }
                if completed_nodes > last_reported_completed
                    && last_progress_report.elapsed() >= CACHED_PROGRESS_INTERVAL
                {
                    let _ = tx.send(CoverageUpdate {
                        hexes: Vec::new(),
                        grid_resolution_m: None,
                        is_finished: false,
                        solved_new_coverage: false,
                        is_preview,
                        version,
                        processed_units: completed_nodes,
                        total_units: nodes.len(),
                        duration_ms: None,
                        outcome: None,
                        timing: None,
                        best_unit_node_colors: None,
                        best_unit_adjacency: None,
                        free_space_centers: None,
                        node_progress: None,
                        finished_node: None,
                        phases: Vec::new(),
                    });
                    wake.notify();
                    last_reported_completed = completed_nodes;
                    last_progress_report = std::time::Instant::now();
                }
            }
            if completed_nodes > last_reported_completed {
                let _ = tx.send(CoverageUpdate {
                    hexes: Vec::new(),
                    grid_resolution_m: None,
                    is_finished: false,
                    solved_new_coverage: false,
                    is_preview,
                    version,
                    processed_units: completed_nodes,
                    total_units: nodes.len(),
                    duration_ms: None,
                    outcome: None,
                    timing: None,
                    best_unit_node_colors: None,
                    best_unit_adjacency: None,
                    free_space_centers: None,
                    node_progress: None,
                    finished_node: None,
                    phases: Vec::new(),
                });
                wake.notify();
            }
        }

        if !failed_cache_positions.is_empty() {
            miss_positions.sort_unstable();
            if !is_preview && policy.checks_terrain_budget() && !verify {
                let discs: Vec<_> = miss_positions
                    .iter()
                    .map(|&position| {
                        let node = &nodes[position];
                        (
                            node.lat,
                            node.lon,
                            node.coverage_range_m.unwrap_or(global_range_m),
                        )
                    })
                    .collect();
                let estimate = tm.coverage_cache_estimate(&discs, coarse_obstruction_enabled);
                if estimate.exceeds_budget() {
                    if let Some(study_budget) = &study_budget {
                        let _ = study_budget.send(estimate);
                        wake.notify();
                    }
                    if let Some(report) = on_budget_exceeded {
                        report(&estimate, &nodes);
                        wake.notify();
                    }
                    return;
                }
            }
            if !is_preview {
                for &position in &miss_positions {
                    if failed_cache_positions.contains(&position) {
                        let node = &nodes[position];
                        let _ = tx.send(CoverageUpdate {
                            hexes: Vec::new(),
                            grid_resolution_m: None,
                            is_finished: false,
                            solved_new_coverage: false,
                            is_preview,
                            version,
                            processed_units: completed_nodes,
                            total_units: nodes.len(),
                            duration_ms: None,
                            outcome: None,
                            timing: None,
                            best_unit_node_colors: None,
                            best_unit_adjacency: None,
                            free_space_centers: None,
                            node_progress: Some((
                                node.id,
                                crate::node_work::NodeWorkStage::Queued,
                                0.0,
                            )),
                            finished_node: None,
                            phases: Vec::new(),
                        });
                    }
                }
            }
        }

        if let Some(perf) = &mut perf {
            perf.set("nodes_from_cache", actual_cached_hits);
        }

        let all_cached = !is_preview && !consume_joint && miss_positions.is_empty();
        if all_cached {
            report_phases(vec![
                PhaseUpdate::skipped(CalcPhase::FetchingTerrain),
                PhaseUpdate::skipped(CalcPhase::PlanningSurfaces),
                PhaseUpdate::skipped(CalcPhase::FetchingLidar),
                PhaseUpdate::skipped(CalcPhase::BuildingSurfaces),
                PhaseUpdate::skipped(CalcPhase::SamplingTerrain),
                PhaseUpdate::skipped(CalcPhase::SolvingCoverage),
            ]);
        }

        let miss_nodes: Vec<ResolvedNodeProfile> = if !is_preview && !consume_joint {
            miss_positions
                .iter()
                .map(|&position| nodes[position].clone())
                .collect()
        } else {
            Vec::new()
        };

        // Downloads cover each missing node's known footprint and run
        // independently of the CPU pool. Cache hits have already folded.
        let preparation =
            (!is_preview && !consume_joint && !miss_positions.is_empty()).then(|| {
                if !measured_node_surface_enabled {
                    report_phases(vec![PhaseUpdate::skipped(CalcPhase::BuildingSurfaces)]);
                }
                crate::coverage_queue::CoveragePreparation::start(
                    crate::coverage_queue::PreparationInputs {
                        nodes: miss_nodes,
                        // Verify still computes every RF path. Tell preparation
                        // to load only already cached terrain and surfaces.
                        cached: vec![verify; miss_positions.len()],
                        range_m: global_range_m,
                        land_cover_needed: lcc.enabled
                            || measured_node_surface_enabled
                            || use_effective_noise,
                        land_cover_padding_m: coverage_land_cover_padding(
                            &ambient_noise_config,
                            use_effective_noise,
                        ),
                        measured_surface: measured_node_surface_enabled,
                        shared_surfaces: Arc::new(Default::default()),
                        propagation: propagation_settings.clone(),
                        terrain: tm.clone(),
                        land_cover: lcm.clone(),
                        lidar_storage: coverage_lidar_storage.clone(),
                        cancel_flag: cancel_flag.clone(),
                        version,
                    },
                    tx.clone(),
                    wake.clone(),
                )
            });

        // Completion belongs to the missing node's identity, not its position
        // in the work queue. A ready node can overtake one that is downloading.
        let miss_total = miss_positions.len();
        let node_steps = std::cell::RefCell::new(vec![0usize; miss_total]);
        let node_step_counts =
            |miss_slot: usize, stage: crate::node_work::NodeWorkStage| -> Vec<PhaseUpdate> {
                use crate::node_work::NodeWorkStage;
                let total = miss_total;
                if total == 0 {
                    return Vec::new();
                }
                // How many steps this node itself is through. A node still
                // queued is through none of them.
                let cleared = match stage {
                    NodeWorkStage::Queued
                    | NodeWorkStage::CheckingLocalData
                    | NodeWorkStage::WaitingForData => 0,
                    NodeWorkStage::FetchingLidar => 0,
                    NodeWorkStage::Surface => 0,
                    NodeWorkStage::Fetching | NodeWorkStage::PreparingProfiles => 1,
                    NodeWorkStage::Solving => 2,
                };
                let mut steps = node_steps.borrow_mut();
                steps[miss_slot] = steps[miss_slot].max(cleared);
                [
                    CalcPhase::BuildingSurfaces,
                    CalcPhase::SamplingTerrain,
                    CalcPhase::SolvingCoverage,
                ]
                .into_iter()
                .enumerate()
                .take(cleared + 1)
                .filter(|&(step, _)| step != 0 || measured_node_surface_enabled)
                .map(|(step, phase)| {
                    PhaseUpdate::counted(
                        phase,
                        steps.iter().filter(|&&done| done > step).count(),
                        total,
                    )
                })
                .collect()
            };

        let report_stage = |node_id: crate::graph::models::NodeId,
                            miss_slot: usize,
                            stage: crate::node_work::NodeWorkStage,
                            fraction: f32| {
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: Some((node_id, stage, fraction)),
                finished_node: None,
                phases: if is_preview || consume_joint {
                    Vec::new()
                } else {
                    node_step_counts(miss_slot, stage)
                },
            });
        };

        let mut preview_positions = if is_preview { 0..nodes.len() } else { 0..0 };
        loop {
            let mut handed_off_snrs = None;
            let ready = if consume_joint {
                joint
                    .as_ref()
                    .and_then(|pass| pass.results.next(&generation))
                    .map(|(position, snrs)| {
                        handed_off_snrs = Some(snrs);
                        (None, position, shared_surface_context.get(position))
                    })
            } else {
                match &preparation {
                    Some(preparation) => preparation.next_ready().map(|ready| {
                        (
                            Some(ready.position),
                            miss_positions[ready.position],
                            Some(ready.context),
                        )
                    }),
                    None => preview_positions
                        .next()
                        .map(|position| (None, position, None)),
                }
            };
            let Some((miss_slot, node_position, surface_context)) = ready else {
                break;
            };
            let n = &nodes[node_position];
            let freq_mhz = n.radio.mhz(freq_mhz);
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                return;
            }
            let _download_context = crate::engine::download_tracker::set_download_context(
                crate::engine::download_tracker::DownloadContext::node_coverage(n),
            );
            let node_index = u32::try_from(node_position).unwrap_or(u32::MAX);

            // Everything from here to the cache write below works on this
            // node's own grid, whose size depends on this node alone.
            let node_res_m = node_res_for(n);
            let range_m = n.coverage_range_m.unwrap_or(global_range_m);

            let mut cached_snrs = None;
            let mut cached_data = None;
            let current_surface = if is_preview {
                0
            } else {
                surface_context
                    .as_ref()
                    .map(|context| context.node_revision(&crate::engine::itm_dsm::Site::new(n)))
                    .unwrap_or(0)
            };
            if !is_preview
                && !consume_joint
                && measured_node_surface_enabled
                && current_surface == 0
                && surface_context
                    .as_ref()
                    .is_none_or(|ctx| ctx.node_needs_surface(&crate::engine::itm_dsm::Site::new(n)))
            {
                surface_fallback_radios += 1;
            }
            if !is_preview
                && !consume_joint
                && policy != CoverageRunPolicy::Recompute
                && !failed_cache_positions.contains(&node_position)
                && let Some(cache_reader) = &cache_reader
                && let Some(fp) = node_data(n)
            {
                cached_data = Some(fp);
                let hash = hash_with_fingerprint(n, current_surface, fp, mode);
                cached_snrs =
                    cache_reader.read_cache_if_current(hash, || node_data(n) == cached_data);
            }

            let mut preview_cells = Vec::new();
            let node_grid = if let Some(grid) = &preview_grid {
                // Sampling and assembly share this bounded visible grid.
                for &(q, r, lat, lon) in &grid.cells {
                    if !generation.is_current() {
                        return;
                    }
                    if crate::engine::terrain::haversine_distance_m(n.lat, n.lon, lat, lon)
                        <= range_m
                    {
                        preview_cells.push((q, r, lat, lon));
                    }
                }
                if preview_cells.is_empty() {
                    continue;
                }
                None
            } else {
                let Some(grid) = NodeHexGrid::build(
                    n.lat,
                    n.lon,
                    range_m,
                    node_res_m,
                    batch_cell_budget,
                    || generation.is_current(),
                ) else {
                    return;
                };
                Some(grid)
            };
            let valid_hexes: &[(i32, i32, f64, f64)] = match &node_grid {
                Some(grid) => &grid.cells,
                None => &preview_cells,
            };

            let mut node_timing = None;
            // Keep overlap reuse when it fits, and make room for this node before any
            // profiles run so its solved hexes survive through free-space folding.
            let expected_noise_entries = if (node_res_m - hex_res_m).abs() <= f64::EPSILON {
                valid_hexes.len()
            } else {
                max_hexes as usize
            };
            receiver_noise.prepare_for_node(expected_noise_entries.saturating_add(1));
            if consume_joint {
                cached_snrs = handed_off_snrs;
                if cached_snrs
                    .as_ref()
                    .is_none_or(|values| values.len() != valid_hexes.len())
                {
                    return;
                }
            }
            let mut cached_secondary = None;
            if produce_joint
                && cached_snrs
                    .as_ref()
                    .is_some_and(|values| values.len() == valid_hexes.len())
            {
                cached_secondary = key(n, current_surface, cached_data, CoverageMode::RxCoverage)
                    .and_then(|hash| {
                        cache_reader
                            .as_ref()?
                            .read_cache_if_current(hash, || node_data(n) == cached_data)
                    });
                if cached_secondary
                    .as_ref()
                    .is_none_or(|values| values.len() != valid_hexes.len())
                {
                    cached_snrs = None;
                }
            }
            let snrs = if let Some(snrs) =
                cached_snrs.filter(|snrs| snrs.len() == valid_hexes.len())
            {
                if !consume_joint {
                    actual_cached_hits += 1;
                    if let Some(perf) = &mut perf {
                        perf.set("nodes_from_cache", actual_cached_hits);
                    }
                }
                if let Some(probe) = &range_probe
                    && probe.is_saturated(&snrs, cached_secondary.as_deref())
                {
                    probe.report(n.id);
                }
                if let (Some(pass), Some(secondary)) = (&joint, cached_secondary) {
                    pass.results.record_data(
                        node_position,
                        cached_data,
                        cached_data,
                        current_surface,
                    );
                    pass.results.publish(node_position, secondary, &generation);
                }
                snrs
            } else {
                let mut attempt = 0;
                let miss_slot_index = miss_slot.unwrap_or(0);
                loop {
                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                        return;
                    }
                    let mut computed_snrs = vec![f32::NEG_INFINITY; valid_hexes.len()];
                    let mut secondary_snrs =
                        produce_joint.then(|| vec![f32::NEG_INFINITY; valid_hexes.len()]);
                    // One bounded blob is shared by every ray/profile emitted
                    // from this node. No PDAL or catalog work occurs inside the
                    // parallel loops below.
                    report_stage(
                        n.id,
                        miss_slot_index,
                        crate::node_work::NodeWorkStage::Surface,
                        0.0,
                    );
                    let site = crate::engine::itm_dsm::Site::new(n);
                    let node_dsm_overlays = surface_context
                        .as_ref()
                        .map(|context| context.overlays_for_node(&site))
                        .unwrap_or_default();
                    let initial_surface_revision = if is_preview {
                        0
                    } else {
                        surface_context
                            .as_ref()
                            .map(|context| context.node_revision(&site))
                            .unwrap_or(0)
                    };
                    let initial_data = node_data(n);
                    let initial_hash = key(n, initial_surface_revision, initial_data, mode);
                    let initial_secondary_hash = produce_joint
                        .then(|| {
                            key(
                                n,
                                initial_surface_revision,
                                initial_data,
                                CoverageMode::RxCoverage,
                            )
                        })
                        .flatten();
                    let (src, dst) = match mode {
                        CoverageMode::TxCoverage => (n, &test_node),
                        CoverageMode::RxCoverage => (&test_node, n),
                        CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
                    };
                    // Every profile runs from the node outward to the sampled
                    // point, whichever direction the link is evaluated in. The
                    // terminals are kept as profiles rather than bare heights
                    // because a surface-referenced antenna cannot be reduced to
                    // one number until the clutter at its end is known.
                    let (near, far) = match mode {
                        CoverageMode::TxCoverage => (src, dst),
                        CoverageMode::RxCoverage => (dst, src),
                        CoverageMode::TwoWayCoverage => unreachable!("handled by two-way runner"),
                    };
                    let eirp = src.prediction_dbm();
                    let rx_sens = dst.rx_sensitivity_dbm;
                    let ant_gain = dst.antenna_gain_dbi;
                    let sys_loss = dst.system_loss_db;
                    let center_lat = n.lat;
                    let center_lon = n.lon;
                    let evaluate_receiver =
                        |location: crate::engine::ambient_noise::ReceiverNoiseLocation<'_>| {
                            let evaluate = || {
                                // Radial rings and finer native grids are not output hexes.
                                // Retain the output-grid values reused during folding instead.
                                if (algorithm == CoverageAlgorithm::RadialSweep
                                    || (node_res_m - hex_res_m).abs() > f64::EPSILON)
                                    && std::ptr::eq(location.radio, &test_node)
                                {
                                    evaluate_noise_at(freq_mhz, location)
                                } else {
                                    noise_at(freq_mhz, location)
                                }
                            };
                            if is_preview {
                                evaluate()
                            } else {
                                crate::engine::download_tracker::with_cached_downloads_only(
                                    evaluate,
                                )
                            }
                            .unwrap_or(f64::NAN)
                        };
                    let fixed_receiver_reference =
                        (use_effective_noise && mode == CoverageMode::RxCoverage).then(|| {
                            evaluate_receiver(coverage_receiver_location(
                                mode,
                                n,
                                &test_node,
                                (center_lat, center_lon),
                            ))
                        });
                    let receiver_reference_at = |lat, lon| {
                        fixed_receiver_reference.unwrap_or_else(|| {
                            coverage_receiver_reference(
                                coverage_receiver_location(mode, n, &test_node, (lat, lon)),
                                use_effective_noise,
                                evaluate_receiver,
                            )
                        })
                    };
                    let secondary_reference = produce_joint.then(|| {
                        coverage_receiver_reference(
                            coverage_receiver_location(
                                CoverageMode::RxCoverage,
                                n,
                                &test_node,
                                (center_lat, center_lon),
                            ),
                            use_effective_noise,
                            evaluate_receiver,
                        )
                    });
                    let terrain_revision = tm.terrain_data_version();
                    let terrain_downloads =
                        crate::engine::terrain::fetcher::download_attempt_generation();
                    let clutter_revision = lcm.data_revision();
                    let clutter_downloads = lcm
                        .download_attempts
                        .load(std::sync::atomic::Ordering::Relaxed);
                    let solve_started = std::time::Instant::now();
                    let download_policy = preparation.as_ref().map_or_else(
                        crate::engine::download_tracker::current_download_policy,
                        |queue| {
                            crate::engine::download_tracker::with_download_generation(
                                queue.download_generation(),
                                crate::engine::download_tracker::current_download_policy,
                            )
                        },
                    );

                    // Rebuild on a fingerprint retry so a newly published crop
                    // can replace the inputs used by the first attempt.
                    let land_cover_snapshot = if lcc.enabled && !is_preview {
                        lcm.prepare_coverage_snapshot(
                            (center_lat, center_lon, range_m),
                            &cancel_flag,
                            version,
                        )
                    } else {
                        None
                    };
                    // Land-cover classes and the composed clutter heights along one
                    // profile from `from` to `to`, shared by both solvers. An empty
                    // profile reads nothing.
                    let class_and_clutter = |from: (f64, f64), to: (f64, f64), samples: &[crate::engine::terrain::ElevationSample]| {
                        let len = samples.len();
                        let mut classes = vec![0; len];
                        let mut clutter = vec![0.0; len];
                        if lcc.enabled && len > 0 {
                            let read_classes = || {
                                if is_preview {
                                    lcm.generate_class_profile(
                                        from.0,
                                        from.1,
                                        to.0,
                                        to.1,
                                        len,
                                        Some(&cancel_flag),
                                        version,
                                    )
                                } else if let Some(snapshot) = &land_cover_snapshot {
                                    snapshot.generate_class_profile(from, to, len, Some(&cancel_flag), version)
                                } else {
                                    lcm.generate_class_profile_cached_worker(
                                        from.0,
                                        from.1,
                                        to.0,
                                        to.1,
                                        len,
                                        Some(&cancel_flag),
                                        version,
                                    )
                                }
                            };
                            classes = match &preparation {
                                Some(queue) => {
                                    crate::engine::download_tracker::with_download_generation(
                                        queue.download_generation(),
                                        read_classes,
                                    )
                                }
                                None => read_classes(),
                            };
                            // A known open class may have zero clutter. A missing
                            // class must not count as such a path in a verified run.
                            if verify && (classes.len() != len || classes.iter().any(|&value| {
                                use crate::engine::landcover::LandCoverClass;
                                LandCoverClass::from_value(value) == LandCoverClass::NoData
                            })) {
                                return None;
                            }
                            clutter = classes.iter().map(|&c| lcc.clutter_height(c)).collect();
                        }
                        let (composed, measured) = crate::engine::itm_dsm::compose_clutter_profile_with_coverage(
                            &clutter,
                            &classes,
                            from,
                            to,
                            &node_dsm_overlays,
                            propagation_settings.itm_dsm.ground_policy,
                        );
                        clutter = composed;
                        if propagation_settings.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
                            && propagation_settings.itm_dsm.coarse_global_obstruction {
                            if is_preview {
                                tm.prepare_coarse_obstruction_profile(samples, from, to, &|| generation.is_current());
                            }
                            let usage = crate::engine::itm_dsm::apply_coarse_obstruction_fallback(
                                &tm,
                                crate::engine::itm_dsm::CoarseProfile {
                                    samples, classes: &classes, start: from, end: to,
                                    measured: &measured, clutter: &mut clutter,
                                    active: &|| generation.is_current(),
                                },
                            );
                            modeled_obstruction_paths.fetch_add(usize::from(usage.estimated), std::sync::atomic::Ordering::Relaxed);
                            modeled_obstruction_missing_paths.fetch_add(usize::from(usage.missing), std::sync::atomic::Ordering::Relaxed);
                            glo_surface_suppressed_paths.fetch_add(usize::from(usage.surface_suppressed), std::sync::atomic::Ordering::Relaxed);
                        }
                        Some((classes, clutter))
                    };

                    // Path loss over one profile from the node outward, shared by both CPU
                    // solvers: the configured model once the path has three or more samples,
                    // free space before that. Each solver passes its own sample spacing and
                    // endpoints, so its arithmetic is unchanged.
                    let terrain_path_loss =
                        |profile: &[f64],
                         clutter: &[f64],
                         classes: &[u8],
                         step_m: f64,
                         dist_m: f64,
                         endpoints: [(f64, f64); 2],
                         direction: CoverageMode| {
                            if profile.len() > 2 {
                                let tx_clut = clutter.first().copied().unwrap_or(0.0);
                                let rx_clut = clutter.last().copied().unwrap_or(0.0);
                                crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                    &propagation_settings,
                                    freq_mhz,
                                    near.height_agl_over(tx_clut),
                                    far.height_agl_over(rx_clut),
                                    step_m,
                                    profile,
                                    crate::engine::propagation::TerminalContext {
                                        receiver_at_start: direction == CoverageMode::RxCoverage,
                                        endpoints: Some(endpoints),
                                        clutter_profile: if propagation_settings.model
                                            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                                            && lcc.enabled && classes.contains(&0)
                                        {
                                            None
                                        } else {
                                            Some(clutter)
                                        },
                                        tx_height_agl_m: near.height_agl_over(tx_clut),
                                        rx_height_agl_m: far.height_agl_over(rx_clut),
                                        tx_clutter_m: tx_clut,
                                        rx_clutter_m: rx_clut,
                                    },
                                )
                                .path_loss_db
                            } else {
                                20.0 * (dist_m.max(1.0) / 1000.0).log10()
                                    + 20.0 * freq_mhz.log10()
                                    + 32.44
                            }
                        };
                    // The terminal-aware dispatcher reads receiver_at_start only for Complete
                    // P.1812. Other models receive identical node-outward heights and slices in
                    // both directional runs, so their existing directional losses are equal.
                    let direction_changes_path_loss = propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812Complete;

                    // Extra loss from the legacy clutter penalty over samples `0..=end`, added on
                    // top of `path_loss`; 0 when land cover or that penalty is off, or the
                    // profile does not reach `end`. Shared by all three solvers (vertex grid, GPU
                    // and CPU radial).
                    let legacy_clutter_penalty =
                        |path_loss: f64,
                         profile: &[f64],
                         clutter: &[f64],
                         classes: &[u8],
                         end: usize,
                         step_m: f64,
                         canopy: Option<&[f64]>| {
                            if !(lcc.enabled && propagation_settings.uses_legacy_clutter_penalty())
                            {
                                return 0.0;
                            }
                            let (Some(profile), Some(clutter), Some(classes)) = (
                                profile.get(..=end),
                                clutter.get(..=end),
                                classes.get(..=end),
                            ) else {
                                return 0.0;
                            };
                            if let Some(canopy) = canopy {
                                crate::engine::itm_dsm::clutter_excess_db_with_canopy(
                                    &propagation_settings,
                                    path_loss,
                                    profile,
                                    clutter,
                                    &canopy[..=end],
                                    classes,
                                    crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                                    near.height_agl_over(clutter[0]),
                                    far.height_agl_over(clutter[end]),
                                    step_m,
                                    freq_mhz,
                                    &lcc,
                                )
                            } else {
                                // Preserve the wrapper's lazy canopy allocation for isolated
                                // vertex profiles; radial prefixes supply one reusable canopy.
                                crate::engine::itm_dsm::clutter_excess_db_with_settings(
                                    &propagation_settings,
                                    path_loss,
                                    profile,
                                    clutter,
                                    classes,
                                    crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                                    near.height_agl_over(clutter[0]),
                                    far.height_agl_over(clutter[end]),
                                    step_m,
                                    freq_mhz,
                                    &lcc,
                                )
                            }
                        };

                    if algorithm == CoverageAlgorithm::VertexGrid {
                        // Roughly 20 chunks (one for a preview) bound the profile data held at
                        // once and give the badge a meaningful fraction to report.
                        let chunk_size = if is_preview {
                            valid_hexes.len().max(1)
                        } else {
                            (valid_hexes.len() / 20).max(1)
                        };
                        let mut offset = 0;
                        for chunk in valid_hexes.chunks(chunk_size) {
                            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                                return;
                            }

                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::PreparingProfiles,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );

                            let profiles_data: Vec<_> = chunk.par_iter().enumerate().filter_map(|(idx, &(_q, _r, lat, lon))| {
                            crate::engine::download_tracker::with_download_policy(download_policy, || {
                            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                                return None;
                            }
                            let dist_m = crate::engine::terrain::haversine_distance_m(center_lat, center_lon, lat, lon);
                            if dist_m > range_m { return None; }
                            let pattern_db = n.pattern_offset_db(
                                crate::graph::models::bearing_deg(center_lat, center_lon, lat, lon)
                            );
                            // There is no path at the radio. Keep the display
                            // placeholder, but verify required inputs here too.
                            if dist_m < Self::MIN_PATH_DISTANCE_M {
                                let point = (center_lat, center_lon);
                                let ground = if is_preview {
                                    tm.get_elevation_sample_blocking(center_lat, center_lon)
                                } else {
                                    tm.get_elevation_sample_cached_worker(center_lat, center_lon)
                                };
                                if ground.source == crate::engine::terrain::ElevationSource::Fallback {
                                    return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                                }
                                let (classes, clutter) = if verify && lcc.enabled {
                                    let Some(profile) = class_and_clutter(point, point, &[ground]) else {
                                        return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                                    };
                                    profile
                                } else {
                                    (vec![0], vec![0.0])
                                };
                                return Some((idx, dist_m, vec![100.0], classes, clutter, pattern_db));
                            }
                            // About one sample per 30 m, clamped to 10..=200 to bound the work.
                            let num_pts = ((dist_m / 30.0).ceil() as usize).clamp(10, 200);
                            let terrain_revision = tm.configuration_revision();
                            let samples = crate::engine::download_tracker::with_download_trigger(
                                crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
                                || sample_coverage_terrain(&tm, [(center_lat, center_lon), (lat, lon)], num_pts, &generation, is_preview),
                            );
                            let Some(profile) = coverage_profile_from_samples(&samples) else {
                                return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                            };
                            if profile.is_empty() { return None; }
                            let Some((classes, clutter)) =
                                class_and_clutter((center_lat, center_lon), (lat, lon), &samples)
                            else {
                                return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                            };
                            if coarse_obstruction_enabled && (!terrain_revision.is_multiple_of(2) || terrain_revision != tm.configuration_revision()) {
                                return Some((idx, dist_m, Vec::new(), Vec::new(), Vec::new(), pattern_db));
                            }
                            let elevation = crate::graph::models::ray_elevation_deg(
                                profile[0] + near.height_agl_over(clutter.first().copied().unwrap_or(0.0)),
                                profile[profile.len()-1] + far.height_agl_over(clutter.last().copied().unwrap_or(0.0)), dist_m);
                            let pattern_db = near.pattern_offset_for_ray_db(crate::graph::models::bearing_deg(center_lat, center_lon, lat, lon), elevation)
                                + far.pattern_offset_for_ray_db(crate::graph::models::bearing_deg(lat, lon, center_lat, center_lon), -elevation);
                            Some((idx, dist_m, profile, classes, clutter, pattern_db))
                        })
                    }).collect();

                            for data in &profiles_data {
                                if data.2.is_empty() {
                                    computed_snrs[offset + data.0] = COVERAGE_UNAVAILABLE_OFFLINE;
                                    if let Some(secondary) = &mut secondary_snrs {
                                        secondary[offset + data.0] = COVERAGE_UNAVAILABLE_OFFLINE;
                                    }
                                }
                            }

                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::Solving,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );

                            let evaluated: Vec<_> = profiles_data
                                .into_par_iter()
                                .filter(|data| !data.2.is_empty())
                                .map(|data| {
                                    let profile = &data.2;
                                    let classes = &data.3;
                                    let clutter = &data.4;

                                    // Spacing is only defined for two or more samples; the
                                    // one-sample placeholder never reaches the model.
                                    let step_m = data.1 / (profile.len().max(2) - 1) as f64;
                                    let mut path_loss = terrain_path_loss(
                                        profile,
                                        clutter,
                                        classes,
                                        step_m,
                                        data.1,
                                        [
                                            (center_lat, center_lon),
                                            (chunk[data.0].2, chunk[data.0].3),
                                        ],
                                        mode,
                                    );
                                    path_loss += legacy_clutter_penalty(
                                        path_loss,
                                        profile,
                                        clutter,
                                        classes,
                                        profile.len() - 1,
                                        step_m,
                                        None,
                                    );
                                    let rsl = eirp - path_loss + ant_gain - sys_loss + data.5;
                                    let snr = rsl
                                        - receiver_reference_at(chunk[data.0].2, chunk[data.0].3);
                                    let secondary = secondary_reference.map(|reference| {
                                        let loss = if direction_changes_path_loss {
                                            let mut loss = terrain_path_loss(
                                                profile,
                                                clutter,
                                                classes,
                                                step_m,
                                                data.1,
                                                [
                                                    (center_lat, center_lon),
                                                    (chunk[data.0].2, chunk[data.0].3),
                                                ],
                                                CoverageMode::RxCoverage,
                                            );
                                            loss += legacy_clutter_penalty(
                                                loss,
                                                profile,
                                                clutter,
                                                classes,
                                                profile.len() - 1,
                                                step_m,
                                                None,
                                            );
                                            loss
                                        } else {
                                            path_loss
                                        };
                                        test_node.prediction_dbm() - loss + n.antenna_gain_dbi
                                            - n.system_loss_db
                                            + data.5
                                            - reference
                                    });
                                    (data.0, snr, secondary)
                                })
                                .collect();

                            for (k, snr, secondary) in evaluated {
                                computed_snrs[offset + k] = if snr.is_nan() {
                                    COVERAGE_UNAVAILABLE_OFFLINE
                                } else {
                                    snr as f32
                                };
                                if let (Some(values), Some(snr)) = (&mut secondary_snrs, secondary)
                                {
                                    values[offset + k] = if snr.is_nan() {
                                        COVERAGE_UNAVAILABLE_OFFLINE
                                    } else {
                                        snr as f32
                                    };
                                }
                            }
                            offset += chunk.len();
                            report_stage(
                                n.id,
                                miss_slot_index,
                                crate::node_work::NodeWorkStage::Solving,
                                offset as f32 / valid_hexes.len().max(1) as f32,
                            );
                        }
                    } else {
                        // Radial Sweep
                        let requested_rays = (360.0 / angular_res.max(0.1)).round() as usize;
                        // A radial value finer than half a rendered hex cannot
                        // improve the interpolated map. The hard cap also
                        // bounds the prefix-profile solves (quadratic in the
                        // number of terrain samples) when old files request
                        // very small angular steps.
                        let useful_rays = ((std::f64::consts::TAU * range_m) / (node_res_m * 0.5))
                            .ceil() as usize;
                        let num_rays = requested_rays.min(useful_rays.max(1)).min(MAX_RADIAL_RAYS);
                        let num_pts = ((range_m / 30.0).ceil() as usize).clamp(10, 200);
                        let mut ray_data: Vec<Vec<f64>> = vec![Vec::new(); num_rays];
                        let mut secondary_ray_data =
                            produce_joint.then(|| vec![Vec::new(); num_rays]);

                        // The whole sweep's terrain is gathered in one pass, so
                        // the badge names that rather than reporting a solve
                        // that has not started.
                        report_stage(
                            n.id,
                            miss_slot_index,
                            crate::node_work::NodeWorkStage::PreparingProfiles,
                            0.0,
                        );
                        let profiles: Vec<CoverageRayProfile> = (0..num_rays).into_par_iter().map(|ray_idx| {
                            crate::engine::download_tracker::with_download_policy(download_policy, || {
                        let angle = (ray_idx as f64 / num_rays as f64) * 360.0;
                        let (mut lat, mut lon) = coverage_radial_point((n.lat, n.lon), angle, range_m);

                        let terrain_revision = tm.configuration_revision();
                        let samples = crate::engine::download_tracker::with_download_trigger(
                            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
                            || sample_coverage_terrain(&tm, [(n.lat, n.lon), (lat, lon)], num_pts, &generation, is_preview),
                        );
                        let (profile, missing_offline) = coverage_ray_from_samples(&samples);

                        // Clutter and surface samples follow the same shortened
                        // path; terrain spacing remains that of the full ray.
                        let fraction = profile.len().saturating_sub(1) as f64 / (num_pts - 1) as f64;
                        (lat, lon) = coverage_profile_point([(n.lat, n.lon), (lat, lon)], fraction);

                        let Some((classes, clutter)) =
                            class_and_clutter((n.lat, n.lon), (lat, lon), &samples[..profile.len()])
                        else {
                            return (ray_idx, Vec::new(), Vec::new(), Vec::new(), true);
                        };
                        if coarse_obstruction_enabled && (!terrain_revision.is_multiple_of(2) || terrain_revision != tm.configuration_revision()) {
                            return (ray_idx, Vec::new(), Vec::new(), Vec::new(), true);
                        }
                        (ray_idx, profile, classes, clutter, missing_offline)
                    })
                    }).collect();

                        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                            return;
                        }

                        report_stage(
                            n.id,
                            miss_slot_index,
                            crate::node_work::NodeWorkStage::Solving,
                            0.5,
                        );

                        let mut solved_on_gpu = false;
                        // The GPU solves previews only. Full runs, which feed the cache, use the
                        // CPU path even when the GPU setting is on.
                        if use_gpu_acceleration
                            && is_preview
                            && let Some(gpu) = gpu_engine.as_ref()
                        {
                            for (ray_idx, profile, _, _, _) in &profiles {
                                if profile.is_empty() {
                                    continue;
                                }
                                ray_data[*ray_idx].push(100.0);
                            }

                            let stride = 2 * num_pts + 2;
                            let mut flat_profiles = Vec::with_capacity(profiles.len() * stride);
                            let mut valid_rays = Vec::with_capacity(profiles.len());
                            for (ray_idx, profile, _, clutter, _) in &profiles {
                                if profile.len() < 2 {
                                    continue;
                                }
                                let step_m = range_m / (num_pts - 1) as f64;
                                flat_profiles.push(step_m as f32);
                                flat_profiles.push(profile.len() as f32);
                                for &v in profile.iter() {
                                    flat_profiles.push(v as f32);
                                }
                                flat_profiles
                                    .extend(std::iter::repeat_n(0.0f32, num_pts - profile.len()));
                                // The shader subtracts this array from the
                                // endpoints so a terminal can stand on bare
                                // ground under a clutter-topped profile. The
                                // profile is bare ground now, so nothing needs
                                // subtracting — but a surface-referenced antenna
                                // stands on top of the clutter at its own end,
                                // which is the same as subtracting a negative
                                // offset. Slot 0 is only ever read for the
                                // transmitter and slot `ring` only for the
                                // receiver, so the two references stay separate.
                                let tx_lift = near
                                    .height_agl_over(clutter.first().copied().unwrap_or(0.0))
                                    - near.antenna_height_agl;
                                for (i, &c) in clutter.iter().take(profile.len()).enumerate() {
                                    let lift = if i == 0 {
                                        tx_lift
                                    } else {
                                        far.height_agl_over(c) - far.antenna_height_agl
                                    };
                                    flat_profiles.push((-lift) as f32);
                                }
                                let written = clutter.len().min(profile.len());
                                flat_profiles
                                    .extend(std::iter::repeat_n(0.0f32, num_pts - written));
                                valid_rays.push(*ray_idx);
                            }

                            'dispatch: {
                                let gpu_params = crate::engine::gpu::ProfileParams {
                                    freq_mhz: freq_mhz as f32,
                                    // Structural heights above ground; any surface
                                    // reference rides in the offset array above.
                                    tx_height_m: near.antenna_height_agl.max(1.0) as f32,
                                    rx_height_m: far.antenna_height_agl.max(1.0) as f32,
                                    step_m: 0.0,
                                    points_per_profile: num_pts as u32,
                                    num_profiles: 0,
                                    _padding: [0; 2],
                                };

                                if !generation.is_current() {
                                    return;
                                }
                                let rings = num_pts - 1;
                                let gain = preview_gain::Sweep {
                                    radios: [near, far],
                                    origin: (n.lat, n.lon),
                                    step_m: range_m / rings as f64,
                                    rings,
                                    rays: num_rays,
                                };
                                let fused = gain.dispatch(
                                    gpu,
                                    &profiles,
                                    &valid_rays,
                                    &generation,
                                    preview_gain::PreviewBatch {
                                        params: gpu_params,
                                        flat: &flat_profiles,
                                        clutter: (lcc.enabled
                                            && propagation_settings.uses_legacy_clutter_penalty())
                                        .then_some(&lcc),
                                    },
                                );
                                let Some((pl_results, offsets)) = fused.or_else(|| {
                                    if !generation.is_current() {
                                        return None;
                                    }
                                    preview_gain::complete_losses(
                                        gpu.try_calculate_propagation_radial(
                                            gpu_params,
                                            &flat_profiles,
                                        ),
                                        valid_rays.len(),
                                        rings,
                                    )
                                    .map(|loss| (loss, None))
                                }) else {
                                    break 'dispatch;
                                };
                                #[cfg(test)]
                                TEST_RADIAL_GPU_DISPATCHES
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if !generation.is_current() {
                                    return;
                                }

                                let Some(results) = generation.map(valid_rays.len(), |vi| {
                                    let ray_idx = valid_rays[vi];
                                    let mut snrs = vec![100.0];
                                    let (_, profile, classes, clutter, _) = &profiles[ray_idx];
                                    let constant = gain.constant_offset(ray_idx);
                                    let step = range_m / rings as f64;
                                    let tx_agl = near.height_agl_over(clutter.first().copied().unwrap_or_default());
                                    let canopy: Vec<f64> = profile
                                        .iter()
                                        .zip(clutter)
                                        .map(|(ground, height)| ground + height.max(0.0))
                                        .collect();
                                    for i in 1..profile.len() {
                                        if !generation.is_current() {
                                            return None;
                                        }
                                        // The batch shape is checked before processing any ray.
                                        let mut path_loss =
                                            f64::from(*pl_results.get(vi * rings + (i - 1))?);
                                        // The preview shader uses a single dominant edge.
                                        // Re-evaluate raised Fresnel obstructions before
                                        // adding the clutter penalty exactly once.
                                        let rx_agl = far.height_agl_over(
                                            clutter.get(i).copied().unwrap_or_default(),
                                        );
                                        let refine = crate::engine::gpu::refine_ridge(
                                            &profile[..=i], step, freq_mhz, tx_agl, rx_agl,
                                        );
                                        if refine {
                                            path_loss = crate::engine::propagation::calculate_path_loss_with_settings(
                                                &propagation_settings, freq_mhz, tx_agl, rx_agl, step, &profile[..=i],
                                            ).path_loss_db;
                                        }
                                        if offsets.is_none() || refine {
                                            path_loss += legacy_clutter_penalty(
                                                path_loss,
                                                profile,
                                                clutter,
                                                classes,
                                                i,
                                                range_m / (num_pts - 1) as f64,
                                                Some(&canopy),
                                            );
                                        }
                                        let pattern_db = constant
                                            .or_else(|| {
                                                offsets
                                                    .as_ref()?
                                                    .get(vi * rings + i - 1)
                                                    .copied()
                                                    .map(f64::from)
                                            })
                                            .unwrap_or_else(|| gain.cpu(&profiles[ray_idx], i));
                                        let rsl =
                                            eirp - path_loss + ant_gain - sys_loss + pattern_db;
                                        let snr = rsl - rx_sens;
                                        snrs.push(snr);
                                    }
                                    Some((ray_idx, snrs))
                                }) else {
                                    return;
                                };
                                for (ray_idx, snrs) in results {
                                    ray_data[ray_idx] = snrs;
                                }
                                solved_on_gpu = true;
                            }
                        }
                        if !solved_on_gpu {
                            let Some(results) = generation.map(profiles.len(), |ray_idx| {
                                let (_, profile, classes, clutter, _) = &profiles[ray_idx];
                                if profile.is_empty() {
                                    return Some((ray_idx, Vec::new(), None));
                                }
                                let step_m = range_m / (num_pts - 1) as f64;
                                let mut snrs = Vec::with_capacity(profile.len());
                                snrs.push(100.0);
                                let mut reverse_snrs = produce_joint.then(|| vec![100.0]);
                                let canopy: Vec<f64> = profile
                                    .iter()
                                    .zip(clutter)
                                    .map(|(ground, height)| ground + height.max(0.0))
                                    .collect();
                                for i in 1..profile.len() {
                                    if !generation.is_current() {
                                        return None;
                                    }
                                    let dist_m = i as f64 * step_m;
                                    let mut path_loss = terrain_path_loss(
                                        &profile[0..=i],
                                        &clutter[..=i],
                                        &classes[..=i],
                                        step_m,
                                        dist_m,
                                        [
                                            (n.lat, n.lon),
                                            coverage_radial_point(
                                                (n.lat, n.lon),
                                                (ray_idx as f64 / num_rays as f64) * 360.0,
                                                dist_m,
                                            ),
                                        ],
                                        mode,
                                    );
                                    path_loss += legacy_clutter_penalty(
                                        path_loss,
                                        profile,
                                        clutter,
                                        classes,
                                        i,
                                        step_m,
                                        Some(&canopy),
                                    );
                                    let angle = (ray_idx as f64 / num_rays as f64) * 360.0;
                                    let (ray_lat, ray_lon) =
                                        coverage_radial_point((n.lat, n.lon), angle, dist_m);
                                    let elevation = crate::graph::models::ray_elevation_deg(
                                        profile[0] + near.height_agl_over(clutter[0]),
                                        profile[i] + far.height_agl_over(clutter[i]),
                                        dist_m,
                                    );
                                    let pattern_db = near.pattern_offset_for_ray_db(
                                        crate::graph::models::bearing_deg(
                                            n.lat, n.lon, ray_lat, ray_lon,
                                        ),
                                        elevation,
                                    ) + far.pattern_offset_for_ray_db(
                                        crate::graph::models::bearing_deg(
                                            ray_lat, ray_lon, n.lat, n.lon,
                                        ),
                                        -elevation,
                                    );
                                    let rsl = eirp - path_loss + ant_gain - sys_loss + pattern_db;
                                    let snr = rsl - receiver_reference_at(ray_lat, ray_lon);
                                    snrs.push(snr);
                                    if let (Some(values), Some(reference)) =
                                        (&mut reverse_snrs, secondary_reference)
                                    {
                                        let loss = if direction_changes_path_loss {
                                            let mut loss = terrain_path_loss(
                                                &profile[..=i],
                                                &clutter[..=i],
                                                &classes[..=i],
                                                step_m,
                                                dist_m,
                                                [(n.lat, n.lon), (ray_lat, ray_lon)],
                                                CoverageMode::RxCoverage,
                                            );
                                            loss += legacy_clutter_penalty(
                                                loss,
                                                profile,
                                                clutter,
                                                classes,
                                                i,
                                                step_m,
                                                Some(&canopy),
                                            );
                                            loss
                                        } else {
                                            path_loss
                                        };
                                        values.push(
                                            test_node.prediction_dbm() - loss + n.antenna_gain_dbi
                                                - n.system_loss_db
                                                + pattern_db
                                                - reference,
                                        );
                                    }
                                }
                                Some((ray_idx, snrs, reverse_snrs))
                            }) else {
                                return;
                            };
                            for (ray_idx, snrs, secondary) in results {
                                if !snrs.is_empty() {
                                    ray_data[ray_idx] = snrs;
                                }
                                if let (Some(values), Some(secondary)) =
                                    (&mut secondary_ray_data, secondary)
                                {
                                    values[ray_idx] = secondary;
                                }
                            }
                        }

                        // Each cell is a bilinear blend of the four surrounding (ray, ring) samples.
                        // If any of the four is absent the cell stays at NEG_INFINITY (unreached).
                        let step_m = range_m / (num_pts - 1).max(1) as f64;
                        for (idx, &(_q, _r, lat, lon)) in valid_hexes.iter().enumerate() {
                            if !generation.is_current() {
                                return;
                            }
                            let dist = crate::engine::terrain::haversine_distance_m(
                                n.lat, n.lon, lat, lon,
                            );
                            let angle_deg = (90.0
                                - crate::graph::models::bearing_deg(n.lat, n.lon, lat, lon))
                            .rem_euclid(360.0);

                            let ray_f = angle_deg / 360.0 * num_rays as f64;
                            let ray_idx0 = ray_f.floor() as usize % num_rays;
                            let ray_frac = ray_f - ray_f.floor();
                            // A zero-weight neighbor contributes neither signal
                            // nor missing terrain to an exact-ray sample.
                            let ray_idx1 = if ray_frac == 0.0 {
                                ray_idx0
                            } else {
                                (ray_idx0 + 1) % num_rays
                            };

                            let dist_f = dist / step_m;
                            let dist_idx0 = dist_f.floor() as usize;
                            let dist_idx1 = dist_f.ceil() as usize;
                            let dist_frac = dist_f - dist_f.floor();

                            if (profiles[ray_idx0].4 && dist_idx1 >= profiles[ray_idx0].1.len())
                                || (profiles[ray_idx1].4 && dist_idx1 >= profiles[ray_idx1].1.len())
                            {
                                computed_snrs[idx] = COVERAGE_UNAVAILABLE_OFFLINE;
                                if let Some(secondary) = &mut secondary_snrs {
                                    secondary[idx] = COVERAGE_UNAVAILABLE_OFFLINE;
                                }
                                continue;
                            }

                            let interpolate = |rays: &[Vec<f64>]| -> Option<f32> {
                                let get_snr = |r_idx: usize, d_idx: usize| -> Option<f64> {
                                    if let Some(snrs) = rays.get(r_idx)
                                        && d_idx < snrs.len()
                                    {
                                        return Some(snrs[d_idx]);
                                    }
                                    None
                                };

                                let s00 = get_snr(ray_idx0, dist_idx0);
                                let s10 = get_snr(ray_idx1, dist_idx0);
                                let s01 = get_snr(ray_idx0, dist_idx1);
                                let s11 = get_snr(ray_idx1, dist_idx1);

                                if let (Some(v00), Some(v10), Some(v01), Some(v11)) =
                                    (s00, s10, s01, s11)
                                {
                                    let v0 = v00 * (1.0 - ray_frac) + v10 * ray_frac;
                                    let v1 = v01 * (1.0 - ray_frac) + v11 * ray_frac;
                                    let v = v0 * (1.0 - dist_frac) + v1 * dist_frac;
                                    Some(if v.is_nan() {
                                        COVERAGE_UNAVAILABLE_OFFLINE
                                    } else {
                                        v as f32
                                    })
                                } else {
                                    None
                                }
                            };
                            if let Some(value) = interpolate(&ray_data) {
                                computed_snrs[idx] = value;
                            }
                            if let (Some(values), Some(rays)) =
                                (&mut secondary_snrs, &secondary_ray_data)
                                && let Some(value) = interpolate(rays)
                            {
                                values[idx] = value;
                            }
                        }
                    }

                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                        return;
                    }
                    let solve_elapsed = solve_started.elapsed();
                    let data_stayed_warm = terrain_revision == tm.terrain_data_version()
                        && terrain_downloads
                            == crate::engine::terrain::fetcher::download_attempt_generation()
                        && clutter_revision == lcm.data_revision()
                        && clutter_downloads
                            == lcm
                                .download_attempts
                                .load(std::sync::atomic::Ordering::Relaxed);
                    // Deliberately not re-read: `surface_context` is frozen for this node (every
                    // retry reuses the same `Arc`, see `coverage_queue`), so its revision cannot
                    // change mid-solve. Only the data fingerprint folded into the hash can, which
                    // is what the retry comparison below detects.
                    let final_data = node_data(n);
                    let final_hash = key(n, initial_surface_revision, final_data, mode);
                    let final_secondary_hash = produce_joint
                        .then(|| {
                            key(
                                n,
                                initial_surface_revision,
                                final_data,
                                CoverageMode::RxCoverage,
                            )
                        })
                        .flatten();
                    // Retry once. A second change is display-only and cannot produce
                    // a service receipt, even if the inventory later changes back.
                    if initial_data != final_data && attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    if let Some(pass) = joint.as_ref().filter(|pass| pass.produce) {
                        pass.results.record_data(
                            node_position,
                            initial_data,
                            final_data,
                            initial_surface_revision,
                        );
                    }
                    if data_stayed_warm && !computed_snrs.contains(&COVERAGE_UNAVAILABLE_OFFLINE) {
                        node_timing = Some(solve_elapsed);
                    }
                    // Persist only a complete solve whose data remained stable. A second
                    // changing pass is displayed but left uncached for the next request.
                    // Revision zero keys the categorical fallback separately from measured data.
                    if !verify
                        && initial_hash == final_hash
                        && !computed_snrs.contains(&COVERAGE_UNAVAILABLE_OFFLINE)
                        && let Some(hash) = final_hash
                        && let Ok(mgr) = cache_mgr.lock()
                        && cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version
                    {
                        mgr.write_cache_if_current(hash, &computed_snrs, || {
                            cancel_flag.load(std::sync::atomic::Ordering::Relaxed) == version
                        });
                    }
                    if initial_data == final_data
                        && let Some(probe) = &range_probe
                        && probe.is_saturated(&computed_snrs, secondary_snrs.as_deref())
                    {
                        probe.report(n.id);
                    }
                    if let Some(secondary) = secondary_snrs {
                        if !verify
                            && initial_secondary_hash == final_secondary_hash
                            && !secondary.contains(&COVERAGE_UNAVAILABLE_OFFLINE)
                            && let Some(hash) = final_secondary_hash
                            && let Ok(mgr) = cache_mgr.lock()
                            && generation.is_current()
                        {
                            mgr.write_cache_if_current(hash, &secondary, || {
                                generation.is_current()
                            });
                        }
                        if let Some(pass) = &joint {
                            pass.results.publish(node_position, secondary, &generation);
                        }
                    }
                    solved_new_coverage |= !is_preview;
                    nodes_solved += 1;
                    break computed_snrs;
                }
            };

            // Train only on real full solves with complete terrain. Cache
            // reads and preview approximations have different costs, and an
            // offline hole skips profiles that the preflight estimate counts.
            if !is_preview && let Some(solve_elapsed) = node_timing {
                let mut work = crate::coverage_eta::CoverageWork::default();
                work.add_node(range_m, node_res_m, angular_res, algorithm);
                timing_units += work.units;
                timing_elapsed += solve_elapsed;
            }

            if fold_params
                .visit(
                    n,
                    node_res_m,
                    valid_hexes,
                    node_grid.as_ref(),
                    &snrs,
                    |(q, r), free, snr| {
                        if free {
                            free_space_hexes.insert((q, r));
                        }
                        let Some(snr) = snr else {
                            return;
                        };
                        if snr == COVERAGE_UNAVAILABLE_OFFLINE {
                            if joint.is_some() {
                                record_reachable_node(
                                    &mut global_grid,
                                    &mut best_unit_margins,
                                    (q, r),
                                    node_index,
                                    n.id,
                                    f64::NEG_INFINITY,
                                );
                            }
                            if joint.is_some() || free_space_hexes.contains(&(q, r)) {
                                unavailable_cells.insert((q, r));
                                unavailable_paths += 1;
                            }
                        } else if snr as f64 >= snr_threshold {
                            // Settle ties by selection order first. `record_reachable_node` only replaces
                            // on a strictly higher margin, so without this the winner would depend on
                            // which ready node happened to be processed first.
                            if let Some(owner) = global_grid.get_mut(&(q, r)) {
                                *owner = preferred_coverage_owner(
                                    *owner,
                                    (snr as f64, n.id),
                                    &node_positions,
                                );
                            }
                            record_reachable_node(
                                &mut global_grid,
                                &mut best_unit_margins,
                                (q, r),
                                node_index,
                                n.id,
                                snr as f64,
                            );
                        }
                    },
                )
                .is_none()
            {
                return;
            }

            completed_nodes += 1;
            if let (Some(preparation), Some(miss_slot)) = (&preparation, miss_slot) {
                preparation.finished(miss_slot);
            }
            let phases = if is_preview || consume_joint {
                Vec::new()
            } else if let Some(miss_slot) = miss_slot {
                let mut steps = node_steps.borrow_mut();
                steps[miss_slot] = 3;
                [
                    CalcPhase::BuildingSurfaces,
                    CalcPhase::SamplingTerrain,
                    CalcPhase::SolvingCoverage,
                ]
                .into_iter()
                .enumerate()
                .filter(|&(step, _)| step != 0 || measured_node_surface_enabled)
                .map(|(step, phase)| {
                    PhaseUpdate::counted(
                        phase,
                        steps.iter().filter(|&&done| done > step).count(),
                        miss_total,
                    )
                })
                .collect()
            } else {
                Vec::new()
            };
            let _ = tx.send(CoverageUpdate {
                hexes: Vec::new(),
                grid_resolution_m: None,
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: completed_nodes,
                total_units: nodes.len(),
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: Some(n.id),
                phases,
            });
            wake.notify();
        }

        if !generation.is_current() {
            return;
        }
        drop(preparation);

        // The boundary graph is kept alongside the colors so a later palette edit can
        // re-color this coverage without recalculating it.
        let owner_adjacency = if (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            && nodes.len() > 1
        {
            best_unit_adjacency(&global_grid)
        } else {
            HashMap::new()
        };
        let node_colors = if (merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage)
            && nodes.len() > 1
        {
            assign_best_unit_colors_from_adjacency(
                nodes.iter().map(|node| node.id),
                &owner_adjacency,
                &best_unit_palette,
            )
        } else {
            HashMap::new()
        };
        let best_unit_nodes: Arc<[CoverageNodeSummary]> = nodes
            .iter()
            .map(|node| CoverageNodeSummary {
                id: node.id,
                name: node.name.clone(),
            })
            .collect::<Vec<_>>()
            .into();
        let node_indices: HashMap<crate::graph::models::NodeId, u32> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, u32::try_from(index).unwrap_or(u32::MAX)))
            .collect();

        // Convert global_grid to HexCells
        report_phases(vec![PhaseUpdate::counted(
            CalcPhase::AssemblingMap,
            0,
            global_grid.len(),
        )]);
        let mut final_hexes = Vec::new();
        let mut visible_cells = 0;
        for (cell_index, (&(q, r), &(snr, ref best_id))) in global_grid.iter().enumerate() {
            if cell_index.is_multiple_of(1_024)
                && cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version
            {
                return;
            }
            let hex = (q, r);
            // Corners come from the grid itself. Deriving them here from a
            // local `lon_to_m` is what let the drawn cell drift away from
            // the cell the data was binned into.
            let vertices = crate::engine::site_finder::hex_cell_polygon(q, r, hex_res_m).to_vec();

            let margins_opt = best_unit_margins
                .as_mut()
                .and_then(|by_hex| by_hex.remove(&hex))
                .map(PendingCoverageMargins::into_vec);

            let color_rgba = match merge_mode {
                CoverageMergeMode::MaxFadeMargin => snr_color_rgba(snr),
                CoverageMergeMode::BestUnit => {
                    if nodes.len() == 1 {
                        snr_color_rgba(snr)
                    } else {
                        *node_colors.get(best_id).unwrap_or(&best_unit_palette[0])
                    }
                }
                CoverageMergeMode::Redundancy => {
                    let count = margins_opt.as_ref().map_or(0, |margins| {
                        margins
                            .iter()
                            .filter(|m| m.fade_margin_db as f64 >= snr_marginal)
                            .count()
                    });
                    crate::coverage_bands::redundancy_color_rgba(count)
                }
                CoverageMergeMode::UniqueCoverage => {
                    let covered_count = margins_opt.as_ref().map_or(0, |margins| {
                        margins
                            .iter()
                            .filter(|m| m.fade_margin_db as f64 >= snr_marginal)
                            .count()
                    });
                    let is_target = target_nodes.as_ref().is_none_or(|t| t.contains(best_id));
                    if covered_count > 1 || !is_target {
                        (0, 0, 0, 0)
                    } else {
                        if nodes.len() == 1 {
                            snr_color_rgba(snr)
                        } else {
                            *node_colors.get(best_id).unwrap_or(&best_unit_palette[0])
                        }
                    }
                }
            };
            let best_unit = margins_opt.and_then(|mut margins| {
                margins.sort_by(|a, b| {
                    b.fade_margin_db
                        .total_cmp(&a.fade_margin_db)
                        .then_with(|| a.node_index.cmp(&b.node_index))
                });
                let fallback_winner = margins.first()?.node_index;
                let winner_index = node_indices
                    .get(best_id)
                    .copied()
                    .unwrap_or(fallback_winner);
                Some(BestUnitCoverage {
                    directional_margins: Vec::new(),
                    nodes: best_unit_nodes.clone(),
                    winner_index,
                    margins,
                })
            });

            visible_cells += usize::from(color_rgba.3 > 0);
            final_hexes.push(HexCell {
                polygon: vertices,
                color_rgba,
                snr_db: snr,
                unavailable_offline: false,
                best_unit,
            });
        }

        // Offer recovery for missing paths even where another node supplies
        // coverage: the winning node and redundancy may still be incomplete.
        let terrain_notice = if !is_preview && on_missing_terrain.is_some() {
            crate::coverage_terrain::missing_terrain_notice(
                &tm.config(),
                unavailable_cells.iter().map(|&(q, r)| hex_to_latlon(q, r)),
            )
        } else {
            None
        };
        // Retain known coverage visually, showing purple only where no node
        // supplies an evaluated reachable result.
        for (q, r) in unavailable_cells {
            if global_grid.contains_key(&(q, r)) {
                continue;
            }
            final_hexes.push(HexCell {
                polygon: crate::engine::site_finder::hex_cell_polygon(q, r, hex_res_m).to_vec(),
                color_rgba: crate::coverage_bands::MISSING_TERRAIN_RGBA,
                snr_db: 0.0,
                unavailable_offline: true,
                best_unit: None,
            });
        }

        let total_units = final_hexes.len();
        let chunk_size = COVERAGE_RESULT_CHUNK_SIZE.min(total_units.max(1));
        let mut sent = 0usize;
        let mut hex_iter = final_hexes.into_iter();
        loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) != version {
                return;
            }
            let chunk: Vec<_> = hex_iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            sent += chunk.len();
            let _ = tx.send(CoverageUpdate {
                hexes: chunk,
                grid_resolution_m: Some(hex_res_m),
                is_finished: false,
                solved_new_coverage: false,
                is_preview,
                version,
                processed_units: 0,
                total_units: 0,
                duration_ms: None,
                outcome: None,
                timing: None,
                best_unit_node_colors: None,
                best_unit_adjacency: None,
                free_space_centers: None,
                node_progress: None,
                finished_node: None,
                phases: if is_preview {
                    Vec::new()
                } else {
                    vec![PhaseUpdate::counted(
                        CalcPhase::AssemblingMap,
                        sent,
                        total_units,
                    )]
                },
            });
            wake.notify();
        }

        let best_unit_node_colors = if merge_mode == CoverageMergeMode::BestUnit
            || merge_mode == CoverageMergeMode::UniqueCoverage
        {
            Some(
                node_colors
                    .iter()
                    .map(|(&node_id, &rgba)| (node_id, rgba))
                    .collect(),
            )
        } else {
            None
        };

        if let Some(perf) = &mut perf {
            perf.set("nodes_solved", nodes_solved);
            perf.set("cells", total_units);
            perf.finished();
        }
        let _ = tx.send(CoverageUpdate {
            hexes: Vec::new(),
            grid_resolution_m: Some(hex_res_m),
            is_finished: true,
            solved_new_coverage,
            is_preview,
            version,
            processed_units: 0,
            total_units: 0,
            duration_ms: Some(start_time.elapsed().as_millis() as u64),
            outcome: Some(crate::jobs::CoverageOutcome {
                service: None,
                visible_cells,
                unavailable_paths,
                surface_fallback_radios,
                modeled_obstruction_paths: modeled_obstruction_paths
                    .load(std::sync::atomic::Ordering::Relaxed),
                modeled_obstruction_missing_paths: modeled_obstruction_missing_paths
                    .load(std::sync::atomic::Ordering::Relaxed),
                glo_surface_suppressed_paths: glo_surface_suppressed_paths
                    .load(std::sync::atomic::Ordering::Relaxed),
            }),
            timing: (timing_units > 0.0).then_some(crate::coverage_eta::CoverageTimingSample {
                key: timing_key,
                units: timing_units,
                elapsed: timing_elapsed,
            }),
            best_unit_node_colors,
            best_unit_adjacency: (merge_mode == CoverageMergeMode::BestUnit
                || merge_mode == CoverageMergeMode::UniqueCoverage)
                .then_some(owner_adjacency),
            free_space_centers: Some(
                free_space_hexes
                    .into_iter()
                    .map(|(q, r)| hex_to_latlon(q, r))
                    .collect(),
            ),
            node_progress: None,
            finished_node: None,
            phases: Vec::new(),
        });
        wake.notify();
        if generation.is_current()
            && let (Some(report), Some(notice)) = (on_missing_terrain, terrain_notice)
        {
            report(notice, &nodes);
            wake.notify();
        }
    }
}
