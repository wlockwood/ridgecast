use super::*;

/// Release the receiver borrow before applying edits. Leave excess messages
/// in order for the next frame, even when a producer is continuously ready.
fn frame_batch<T>(rx: Option<&std::sync::mpsc::Receiver<T>>, ctx: &egui::Context) -> Vec<T> {
    const MAX_MESSAGES: usize = 64;
    let Some(rx) = rx else {
        return Vec::new();
    };
    let batch: Vec<_> = rx.try_iter().take(MAX_MESSAGES).collect();
    if batch.len() == MAX_MESSAGES {
        ctx.request_repaint();
    }
    batch
}

fn site_completion_status(
    saved: Option<&crate::engine::site_assumptions::SiteScanAssumptions>,
    empty: bool,
) -> String {
    let mut status = "Scan Complete".to_owned();
    if let Some(snapshot) = saved {
        if empty && let Some(tp) = &snapshot.target_points {
            if snapshot.placement.as_ref().is_some_and(|p| p.accepted > 0) {
                // Worker counts distinguish unavailable paths from below-threshold margins.
                status.push_str(" · ");
                status.push_str(&snapshot.data_availability);
            } else if snapshot.placement.is_none() {
                status.push_str(if tp.min_fade_margin_db.is_some() {
                    " · 0 candidates met the minimum fade margin for all targets"
                } else {
                    " · no candidates had complete target path data"
                });
            }
        }
        if let Some(report) = &snapshot.placement {
            status.push_str(" · ");
            status.push_str(&report.summary());
        }
    }
    status
}

impl RidgeCastApp {
    /// Per-frame UI-thread drain of every worker channel (links, coverage, I/O, site scores,
    /// downloads). Uses only non-blocking `try_recv`, and each handler checks the epoch, version
    /// or identity carried by the message so replies for superseded work are discarded.
    pub(crate) fn process_background_messages(&mut self, ctx: &egui::Context) {
        self.coverage_display.hover.begin_frame();
        self.poll_fit_coverage();
        self.refresh_download_snapshot(ctx);
        self.drain_profiles_and_population(ctx);
        self.drain_link_inspection(ctx);
        self.drain_area_counts_and_gpu();
        self.drain_site_scores(ctx);
        self.drain_link_solve(ctx);
        self.drain_document_and_cache(ctx);
        self.drain_site_import(ctx);
        self.drain_coverage(ctx);
        self.drain_site_export(ctx);
        self.drain_site_results(ctx);
        self.drain_site_downloads(ctx);
    }

    // At most one snapshot per reporting interval. Keep the last rows when a
    // transfer is updating them and never hold the tracker lock while painting.
    fn refresh_download_snapshot(&mut self, ctx: &egui::Context) {
        let interval = std::time::Duration::from_millis(50);
        if let Some(last) = self.downloads.snapshot_time
            && last.elapsed() < interval
        {
            ctx.request_repaint_after(interval.saturating_sub(last.elapsed()));
            return;
        }
        match crate::engine::download_tracker::DOWNLOAD_TRACKER.try_read() {
            Ok(rows) => {
                self.downloads.snapshot = rows.values().cloned().collect();
                self.downloads.snapshot_time = Some(std::time::Instant::now());
            }
            Err(std::sync::TryLockError::WouldBlock) => ctx.request_repaint_after(interval),
            Err(std::sync::TryLockError::Poisoned(lock)) => {
                self.downloads.snapshot = lock.into_inner().values().cloned().collect();
                self.downloads.snapshot_time = Some(std::time::Instant::now());
            }
        }
    }

    fn drain_profiles_and_population(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.ruler.profile_rx.as_ref() {
            match rx.try_recv() {
                Ok((revision, profile)) => {
                    self.ruler.profile_rx = None;
                    self.ruler.profile_cancel = None;
                    if self.ruler.profile_pending_revision == Some(revision) {
                        self.ruler.profile_pending_revision = None;
                        self.ruler.profile = profile;
                    }
                    self.start_ruler_profile_if_ready(ctx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.ruler.profile_rx = None;
                    self.ruler.profile_cancel = None;
                    self.ruler.profile_pending_revision = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.coverage_display.population_rx {
            match rx.try_recv() {
                Ok((version, data_revision, population)) => {
                    self.coverage_display.population_rx = None;
                    if version == self.coverage_run.active_coverage_version {
                        self.coverage_display.population = Some(population);
                        self.coverage_display.population_data_revision = data_revision;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.coverage_display.population_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.current_full_coverage().is_some()
            && self.coverage_display.population.is_some()
            && self.coverage_display.population_rx.is_none()
            && self.coverage_display.population_data_revision
                != self.population_manager.data_revision()
        {
            self.start_coverage_population_calculation(ctx);
        }
        // Noise floors are sampled once per link solve, so a WorldPop tile that
        // finishes downloading afterwards leaves every node's population field
        // reading "None" until something unrelated forces a recalculation. The
        // guards keep this to one re-run per tile: the revision only moves when
        // a tile is actually loaded, and a run in flight will publish the newer
        // revision itself.
        if !self.link_run.is_calculating
            && !self.link_run.ambient_noise_results.is_empty()
            && self.ambient_noise_population_data_revision
                != self.population_manager.data_revision()
        {
            self.trigger_recalculation(ctx, None);
        }
    }

    fn drain_link_inspection(&mut self, ctx: &egui::Context) {
        self.poll_link_profile();
        self.profile.poll_link_profile_export();
        let link_messages = frame_batch(self.link_inspection.link_eval_rx.as_ref(), ctx);
        for message in link_messages {
            match message {
                crate::app::LinkEvaluationMessage::Path {
                    kind,
                    source_id,
                    target_id,
                    endpoints,
                    points,
                    identity,
                } => {
                    let key = (kind, source_id, target_id);
                    if self.link_inspection.link_eval_pending.get(&key) != Some(&identity) {
                        continue;
                    }
                    self.link_inspection.link_eval_pending.remove(&key);
                    if self.link_evaluation_identity(source_id, target_id).as_ref()
                        != Some(&identity)
                    {
                        continue;
                    }
                    match kind {
                        crate::app::LinkPathKind::Preview => {
                            let current_endpoints = self
                                .mesh
                                .get_node(source_id)
                                .zip(self.mesh.get_node(target_id))
                                .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);
                            if current_endpoints == Some(endpoints) {
                                self.link_inspection.preview_link_eval =
                                    Some(crate::app::PreviewLinkEval {
                                        source_id,
                                        target_id,
                                        endpoints,
                                        points,
                                    });
                            }
                        }
                        crate::app::LinkPathKind::SelectedOverlay => {
                            let current_endpoints = self
                                .mesh
                                .get_node(source_id)
                                .zip(self.mesh.get_node(target_id))
                                .map(|(src, dst)| [(src.lat, src.lon), (dst.lat, dst.lon)]);
                            if self.link_inspection.selected_link == Some((source_id, target_id))
                                && current_endpoints == Some(endpoints)
                            {
                                self.link_inspection.selected_link_eval = Some(points);
                            }
                        }
                    }
                }
            }
        }

        let mut selected_link_details = None;
        let mut selected_link_details_disconnected = false;
        if let Some(rx) = &self.link_inspection.selected_link_details_rx {
            match rx.try_recv() {
                Ok(details) => selected_link_details = Some(details),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    selected_link_details_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(details) = selected_link_details {
            self.link_inspection.selected_link_details_pending = None;
            self.link_inspection.selected_link_details_rx = None;
            if self.link_inspection.selected_link == Some((details.source_id, details.target_id))
                && details.propagation == self.radio_settings.propagation_settings
                && details.document_epoch == self.network_document.epoch
                && details.authored_revision == self.network_document.revision
            {
                self.link_inspection.selected_link_details = Some(details);
            }
        } else if selected_link_details_disconnected {
            self.link_inspection.selected_link_details_pending = None;
            self.link_inspection.selected_link_details_rx = None;
        }
    }

    fn drain_area_counts_and_gpu(&mut self) {
        let mut area_count_result = None;
        let mut area_count_disconnected = false;
        if let Some(rx) = &self.downloads.download_area_count_rx {
            match rx.try_recv() {
                Ok(result) => area_count_result = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    area_count_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = area_count_result {
            self.downloads.show_download_area_confirm = Some(result);
            self.downloads.download_area_count_rx = None;
        } else if area_count_disconnected {
            self.downloads.download_area_count_rx = None;
        }

        let mut lc_area_count_result = None;
        let mut lc_area_count_disconnected = false;
        if let Some(rx) = &self.downloads.land_cover_download_area_count_rx {
            match rx.try_recv() {
                Ok(result) => lc_area_count_result = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    lc_area_count_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = lc_area_count_result {
            self.downloads.show_land_cover_download_area_confirm = Some(result);
            self.downloads.land_cover_download_area_count_rx = None;
        } else if lc_area_count_disconnected {
            self.downloads.land_cover_download_area_count_rx = None;
        }

        if let Some(rx) = &self.gpu_engine_rx
            && let Ok(engine) = rx.try_recv()
        {
            self.gpu_engine = engine;
            self.use_gpu_acceleration = self.gpu_engine.is_some();
            self.gpu_engine_rx = None;
        }
    }

    fn drain_site_scores(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.link_run.site_score_rx {
            let mut disconnected = false;
            for received in 0..256 {
                if received == 255 {
                    ctx.request_repaint();
                }
                match rx.try_recv() {
                    Ok((generation, use_population, id, signature, score)) => {
                        self.graph_display.site_score_cache.insert_if_current(
                            generation,
                            use_population,
                            id,
                            signature,
                            score,
                        );
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                self.link_run.site_score_rx = None;
                self.graph_display.site_score_cache.active_worker_population = None;
            }
        }
    }

    fn drain_link_solve(&mut self, ctx: &egui::Context) {
        let mut calc_disconnected = false;
        if let Some(rx) = &self.link_run.rx {
            let frame = calc_frame_messages(rx);
            calc_disconnected = frame.disconnected;
            if frame.budget_exhausted {
                ctx.request_repaint();
            }
            for msg in frame.messages {
                match msg {
                    CalcMessage::Progress(done, total, status) => {
                        self.link_run.progress = if total > 0 {
                            (done as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        self.link_run.status = status;
                    }
                    CalcMessage::Phases(updates) => {
                        for update in updates {
                            self.link_run.link_phases.apply(update);
                        }
                    }
                    CalcMessage::NodeStages(stage, stages) => {
                        for (node_id, fraction) in stages {
                            self.node_work.begin(
                                node_id,
                                crate::app::node_work::WorkSource::Links,
                                stage,
                            );
                            self.node_work.advance(node_id, fraction);
                        }
                    }
                    CalcMessage::NodesRetired(node_ids) => {
                        for node_id in node_ids {
                            self.node_work
                                .finish(node_id, crate::app::node_work::WorkSource::Links);
                        }
                    }
                    CalcMessage::PartialResult(links) => {
                        for link in links {
                            self.mesh.add_link(link);
                        }
                    }
                    CalcMessage::NoiseResults(results, population_data_revision) => {
                        // Each solve samples every enabled receiver. Replacing the snapshot
                        // also retires entries for nodes that were disabled or removed.
                        let old = std::mem::replace(
                            &mut self.link_run.ambient_noise_results,
                            Arc::new(results),
                        );
                        rayon::spawn(move || drop(old));
                        self.ambient_noise_population_data_revision = population_data_revision;
                    }
                    CalcMessage::LinkCacheStarted(cache) => {
                        let changed = self.mesh.network_link_cache.as_ref().is_none_or(|old| {
                            old.inputs != cache.inputs || old.len() != cache.len()
                        });
                        if changed {
                            self.document_save.note_link_cache_change();
                        }
                        let old = self.mesh.network_link_cache.replace(cache);
                        if old.is_some() {
                            rayon::spawn(move || drop(old));
                        }
                    }
                    CalcMessage::LinkCacheRecords(records) => {
                        if let Some(cache) = &mut self.mesh.network_link_cache {
                            let previous = cache.len();
                            cache.append(records);
                            if cache.len() != previous {
                                self.document_save.note_link_cache_change();
                            }
                        }
                    }
                    CalcMessage::LinkInputs(inputs) => {
                        if !self.link_run.links_superseded {
                            self.mesh.links_inputs = Some(inputs);
                        }
                    }
                    CalcMessage::Finished => {
                        self.link_run.is_calculating = false;
                        self.link_run.cancel = None;
                        self.node_health.invalidate();
                        self.graph_display.centrality_cache.clear();
                        self.graph_display.node_sort_scores.invalidate();
                        self.link_run.link_phases.finish();
                        // Badges outlive the run that raised them otherwise.
                        // Nothing in the link pass reports a node as finished
                        // individually, so without this every node kept the
                        // stage it was last seen in -- typically "Fetching
                        // LiDAR 100%" -- for the rest of the session, next to
                        // links that had plainly already been drawn.
                        //
                        // Only this pass's badges: the two passes share one
                        // tracker, and clearing all of it would erase badges
                        // belonging to a coverage run that is still going.
                        self.node_work.retire_links();
                    }
                }
            }
        }
        if calc_disconnected {
            self.link_run.rx = None;
            self.link_run.cancel = None;
            if self.link_run.is_calculating {
                self.link_run.is_calculating = false;
                self.link_run.links_superseded = true;
                self.mesh.links_inputs = None;
                self.node_health.invalidate();
                self.graph_display.centrality_cache.clear();
                self.link_run.link_phases.finish();
                self.node_work.retire_links();
            }
        }
    }

    fn drain_document_and_cache(&mut self, ctx: &egui::Context) {
        self.poll_starter(ctx);
        let io_messages = frame_batch(self.io_rx.as_ref(), ctx);
        for msg in io_messages {
            match msg {
                crate::app::IoMessage::CoverageBudgetExceeded(version, pending) => {
                    if version == self.coverage_run.active_coverage_version {
                        self.coverage_run.is_calculating_coverage = false;
                        self.coverage_run.phases = Default::default();
                        self.coverage_run.pending_coverage_request = Some(pending);
                    }
                }
                crate::app::IoMessage::CoverageTerrainMissing(version, pending) => {
                    let config = self.terrain_manager.config();
                    if version == self.coverage_run.active_coverage_version
                        && config.ask_to_enable_missing_terrain
                        && !pending.notice.dataset.is_enabled(&config)
                    {
                        self.coverage_run.pending_coverage_terrain = Some(pending);
                    }
                }
                crate::app::IoMessage::StartupNetworkLoadFinished(request) => {
                    if !self.network_document.finish_load(request) {
                        continue;
                    }
                    self.coverage_settings.workspace_ready = true;
                    self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
                }
                crate::app::IoMessage::NetworkLoaded(loaded) => {
                    let crate::app::LoadedNetwork {
                        requested_path,
                        disk_revision,
                        duration,
                        path,
                        mesh,
                        baseline,
                        remember,
                        migrated,
                        request,
                    } = *loaded;
                    // Only the awaited load can have been overtaken by edits.
                    // A stale one was canceled or superseded, so it is dropped
                    // silently even when no other load is still running.
                    let current = self.network_document.is_current_load(request);
                    if !self.network_document.finish_load(request) {
                        if current {
                            self.cancel_bundle_adoption();
                            self.error_dialog = Some("The current project changed while the selected file was loading. Its changes were retained; open the file again to continue.".into());
                        }
                        continue;
                    }
                    self.current_network_path = Some(path.clone());
                    self.mesh = mesh;
                    self.leave_starter(ctx);
                    self.apply_imported_bundle_assumptions(&requested_path, ctx);
                    self.finish_network_install(baseline, ctx, true);
                    self.network_document.disk_revision = Some(disk_revision);
                    if remember {
                        self.add_recent_network(path.clone());
                    }
                    if migrated {
                        self.imports.migration_warning = Some(
                            "An old network version was found and migrated in memory. Save the network to write the current format.".to_string(),
                        );
                    }
                    println!(
                        "[Timing] Loaded network from {} (took {} ms)",
                        path.display(),
                        duration.as_millis()
                    );
                }
                crate::app::IoMessage::NetworkLoadFailed(request, error) => {
                    // Edits made while loading do not change that the awaited
                    // load failed, so it is reported either way. Stale ones are
                    // dropped silently.
                    let current = self.network_document.is_current_load(request);
                    self.network_document.finish_load(request);
                    if current {
                        self.cancel_bundle_adoption();
                        // A failed explicit load can supersede the startup
                        // worker. Finish initialization for the retained mesh.
                        self.coverage_settings.workspace_ready = true;
                        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
                        self.error_dialog = Some(error);
                    }
                }
                crate::app::IoMessage::CacheBudgetsLoaded(activation) => {
                    let budgets = self.cache_budget_state.loaded(activation);
                    crate::engine::disk_cache::set_budgets(budgets);
                    crate::engine::disk_cache::request_eviction();
                }
                crate::app::IoMessage::SettingsSaveFinished(kind, generation, result) => {
                    if kind == crate::app::SettingsSaveKind::CacheBudgets {
                        if let Some(budgets) = self.cache_budget_state.finish_save(
                            &mut self.settings_save_state,
                            generation,
                            result,
                        ) {
                            crate::engine::disk_cache::set_budgets(budgets);
                            crate::engine::disk_cache::request_eviction();
                        }
                    } else {
                        self.settings_save_state.finish(kind, generation, result);
                    }
                }
                crate::app::IoMessage::CacheDirectoryPrepared(generation, result) => {
                    let kind = crate::app::SettingsSaveKind::CacheDirectory;
                    let result = result.and_then(|prepared| {
                        let sources_match = self.local_data.ready_for_cache_change()
                            && self.cache_source_revisions() == prepared.source_revisions
                            && self.terrain_manager.config().local_dem_sources
                                == prepared.terrain_manager.config().local_dem_sources
                            && self.land_cover_config.worldcover_sources
                                == prepared.land_cover_manager.worldcover_sources();
                        sources_match.then_some(prepared).ok_or_else(|| {
                            "Registered sources changed during preparation. Apply the cache folder again.".to_owned()
                        })
                    });
                    match result {
                        Ok(prepared)
                            if self.settings_save_state.finish(kind, generation, Ok(())) =>
                        {
                            let target = prepared.target.clone();
                            self.apply_cache_layout(ctx, prepared);
                            self.queue_settings_save(kind, &CACHE_DIRECTORY_SAVE, move || {
                                crate::app::config::save_cache_directory(&target)
                            });
                        }
                        Err(error) => {
                            self.settings_save_state
                                .finish(kind, generation, Err(error));
                        }
                        _ => {}
                    }
                }
                crate::app::IoMessage::NodesImported(duration, mut nodes, epoch, groups) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    println!(
                        "[Timing] Loaded Legacy Site List (took {} ms)",
                        duration.as_millis()
                    );
                    if let Err(error) = resolve_legacy_import_ids(&mut self.mesh, &mut nodes) {
                        self.compaction_warning_dismissed = false;
                        self.error_dialog = Some(error);
                        continue;
                    }
                    // Paired with whatever each import overwrote, so the whole
                    // file lands as one undoable step rather than as a change
                    // the user can only walk back by reloading.
                    self.flush_system_selection_edits();
                    self.commit_groups_edit();
                    let before_groups = self.mesh.groups.clone();
                    let resolved_pre_groups = if nodes.is_empty() {
                        Vec::new()
                    } else {
                        self.mesh.resolve_import_group_target(&groups.target)
                    };
                    let mut imported: Vec<(Option<NodeProfile>, NodeProfile)> = Vec::new();
                    let mut imported_ids: Vec<crate::graph::models::NodeId> = Vec::new();
                    let mut added_count: usize = 0;
                    let mut updated_count: usize = 0;
                    let mut import_commands = Vec::new();
                    for mut node in nodes {
                        let replaced = self.mesh.get_node(node.id).cloned();
                        if let Some(existing) = &replaced {
                            node.attributes.clone_from(&existing.attributes);
                            for gid in &existing.groups {
                                node.add_group(gid.clone());
                            }
                        }
                        for gid in &resolved_pre_groups {
                            node.add_group(gid.clone());
                        }
                        if replaced.as_ref() == Some(&node) {
                            imported_ids.push(node.id);
                            continue;
                        }
                        if let Some(system) = &node.system_id
                            && let Some(command) = self.materialize_system_command(system)
                        {
                            import_commands.push(command);
                        }
                        if replaced.is_some() {
                            updated_count += 1;
                        } else {
                            added_count += 1;
                        }
                        imported_ids.push(node.id);
                        self.mesh.add_node(node.clone());
                        imported.push((replaced, node));
                    }
                    if self.mesh.groups != before_groups {
                        import_commands.push(NetworkCommand::GroupsChanged {
                            before: before_groups,
                            after: self.mesh.groups.clone(),
                        });
                        self.groups.new_group_color_draft = self.mesh.next_default_group_color();
                    }
                    if !imported.is_empty() {
                        import_commands.push(NetworkCommand::MultipleNodesImported(imported));
                        self.push_command(if import_commands.len() == 1 {
                            import_commands.pop().expect("one import command")
                        } else {
                            NetworkCommand::Compound(import_commands)
                        });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    if !imported_ids.is_empty() {
                        self.imports.node_import_report = Some(crate::app::NodeImportReport {
                            title: "Site List Import".to_string(),
                            summary: format!(
                                "Processed {} site{} ({} added, {} updated).",
                                imported_ids.len(),
                                if imported_ids.len() == 1 { "" } else { "s" },
                                added_count,
                                updated_count,
                            ),
                            default_group_suggestion: groups.suggested_name,
                            node_ids: imported_ids,
                            group_target: Default::default(),
                        });
                    }
                }
                crate::app::IoMessage::ImportError(error) => {
                    self.error_dialog = Some(error);
                }
                crate::app::IoMessage::RadioMobileImported(
                    duration,
                    mesh,
                    result,
                    epoch,
                    revision,
                    groups,
                ) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    if revision != self.network_document.authored_revision() {
                        self.error_dialog = Some("The network changed while importing. Your edits were retained; retry the import to apply it to the current network.".into());
                        continue;
                    }
                    let applied_changes = result.added_nodes > 0 || result.changed_systems > 0;
                    if applied_changes {
                        // The import worker started from a copy of this network,
                        // so what arrives is a merge rather than a replacement:
                        // record the swap instead of dropping the history.
                        let before = std::sync::Arc::new(std::mem::replace(&mut self.mesh, mesh));
                        self.coverage_settings.hex_resolution_m =
                            self.mesh.config.coverage_hex_resolution_m;
                        self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
                        self.groups.new_group_color_draft = self.mesh.next_default_group_color();
                        let after = std::sync::Arc::new(self.mesh.clone());
                        self.push_command(NetworkCommand::NetworkReplaced { before, after });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    if !result.added_node_ids.is_empty() {
                        self.imports.node_import_report = Some(crate::app::NodeImportReport {
                            title: "Radio Mobile Import".to_string(),
                            summary: format!(
                                "Added {} node{} ({} unchanged, {} system{} changed).",
                                result.added_nodes,
                                if result.added_nodes == 1 { "" } else { "s" },
                                result.unchanged_nodes,
                                result.changed_systems,
                                if result.changed_systems == 1 { "" } else { "s" },
                            ),
                            default_group_suggestion: groups.suggested_name,
                            node_ids: result.added_node_ids.clone(),
                            group_target: Default::default(),
                        });
                    }
                    if !result.units_with_multiple_systems.is_empty() {
                        self.imports.show_rm_warnings = Some(result.units_with_multiple_systems);
                    }
                    if !result.node_collisions.is_empty() {
                        self.imports.rm_import_collisions = Some(crate::app::RmImportConflicts {
                            collisions: result
                                .node_collisions
                                .into_iter()
                                .map(|collision| crate::app::RmImportCollision {
                                    ours: collision.ours,
                                    theirs: collision.theirs,
                                    use_theirs: false,
                                })
                                .collect(),
                            group_target: groups.target,
                        });
                    } else if !applied_changes && result.unchanged_nodes > 0 {
                        self.imports.rm_import_no_changes = Some(result.unchanged_nodes);
                    }
                    println!(
                        "[Timing] Loaded Radio Mobile export (took {} ms)",
                        duration.as_millis()
                    );
                }
                crate::app::IoMessage::NetworkMerged(
                    duration,
                    path,
                    mesh,
                    result,
                    epoch,
                    revision,
                ) => {
                    if self.is_online_network() || epoch != self.network_document.epoch {
                        continue;
                    }
                    if revision != self.network_document.authored_revision() {
                        self.error_dialog = Some("The network changed while importing. Your edits were retained; retry the import to apply it to the current network.".into());
                        continue;
                    }
                    if result.changed_network() {
                        // The worker merged into a copy of this network, so
                        // what arrives is the network plus the import: record
                        // the swap rather than dropping the undo history.
                        let before = std::sync::Arc::new(std::mem::replace(&mut self.mesh, mesh));
                        self.groups.new_group_color_draft = self.mesh.next_default_group_color();
                        let after = std::sync::Arc::new(self.mesh.clone());
                        self.push_command(NetworkCommand::NetworkReplaced { before, after });
                        self.save_network();
                        self.trigger_recalculation(ctx, None);
                    }
                    println!(
                        "[Timing] Merged network from {} (took {} ms)",
                        path.display(),
                        duration.as_millis()
                    );
                    let default_group_suggestion = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_string();
                    self.imports.network_merge_report = Some(crate::app::NetworkMergeReport {
                        path,
                        result,
                        default_group_suggestion,
                        group_target: Default::default(),
                    });
                }
                crate::app::IoMessage::ChirpExported(path, count) => {
                    self.link_run.status =
                        format!("Exported {count} CHIRP memories to {}", path.display());
                }
                crate::app::IoMessage::LinksExported(path) => {
                    self.link_run.status = format!("Exported links to {}", path.display());
                }
            }
        }
    }

    fn drain_site_import(&mut self, ctx: &egui::Context) {
        let mut site_finder_import = None;
        self.poll_site_suppression(ctx);
        if self.performance.poll() {
            self.performance
                .calibrate_coverage(&mut self.coverage_run.eta);
        }
        let mut site_finder_import_disconnected = false;
        if let Some(rx) = &self.site_scan.import_rx {
            match rx.try_recv() {
                Ok(result) => site_finder_import = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    site_finder_import_disconnected = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = site_finder_import {
            self.site_scan.import_rx = None;
            if self.site_scan.import_epoch != self.network_document.epoch {
                self.site_scan.status =
                    "Import discarded because the network document changed.".into();
            } else {
                match result {
                    Ok((path, export)) => {
                        self.reset_site_water_snapshot();
                        self.site_scan.suppression_work.cancel();
                        self.site_settings.show_resolution_preview = false;
                        self.invalidate_site_rankings();
                        self.site_scan.results = export.results;
                        self.site_scan.overlay_results = export.overlay_results;
                        self.site_scan.overlay_baseline = self.site_scan.overlay_results.len();
                        self.site_scan.display_suppression = export.display_suppression;
                        self.site_scan.completed_assumptions = export.assumptions.map(Arc::new);
                        self.site_scan.scan_assumptions = None;
                        self.site_scan.scan_coverage = None;
                        self.site_scan.start_time = None;
                        self.site_scan.version = self.site_scan.version.wrapping_add(1);
                        self.site_scan
                            .cancel_flag
                            .store(self.site_scan.version, std::sync::atomic::Ordering::SeqCst);
                        (self.site_scan.tx, self.site_scan.rx) =
                            crate::site_results::latest_channel();
                        self.site_display.raster = None;
                        self.site_display.vector_cache = None;
                        self.site_display.vector_work.cancel();
                        self.site_display.raster_work.cancel();
                        self.site_display.render_revision =
                            self.site_display.render_revision.wrapping_add(1);
                        self.site_scan.highlighted_site = None;
                        self.site_scan.site_workbench.shortlist.clear();
                        self.site_scan.progress = 1.0;
                        let total =
                            self.site_scan.results.len() + self.site_scan.overlay_results.len();
                        self.site_scan.status =
                            format!("Imported {total} cells from {}", path.display());
                    }
                    Err(error) => self.site_scan.status = format!("Import failed: {error}"),
                }
            }
        } else if site_finder_import_disconnected {
            self.site_scan.import_rx = None;
        }
    }

    fn drain_coverage(&mut self, ctx: &egui::Context) {
        // Each update may carry hundreds of polygons. Work through a bounded
        // amount per frame so finishing a large run cannot monopolize egui's
        // UI thread; progress-only updates drain with a higher cap so large
        // cached runs do not throttle behind the UI refresh rate.
        let mut hex_updates = 0usize;
        let mut progress_updates = 0usize;
        while hex_updates < COVERAGE_UPDATES_PER_FRAME
            && progress_updates < COVERAGE_PROGRESS_UPDATES_PER_FRAME
        {
            let Some(mut update) = crate::app::coverage_hover::take_update(
                &mut self.coverage_display.hover,
                &mut self.coverage_run.pending_coverage_update,
                &self.coverage_run.rx,
                &self.coverage_display.cache,
                crate::app::coverage_hover::Publication {
                    version: self.coverage_run.active_coverage_version,
                    started: self.coverage_run.has_received_first_chunk_for_version,
                },
            ) else {
                break;
            };
            let is_current = update.version == self.coverage_run.active_coverage_version;
            let counts_as_hex_work = !update.hexes.is_empty() || update.is_finished;
            let finished_current = is_current && update.is_finished;
            // Only the current run may touch badges. A superseded worker keeps
            // sending for a while after it is canceled, and its readings are
            // about a selection that is no longer on screen. Its badges are
            // retired wholesale by `begin_coverage_run`, so nothing here has to
            // guess which of them are still wanted.
            if is_current {
                if let Some((node_id, stage, fraction)) = update.node_progress.take() {
                    self.node_work.begin(
                        node_id,
                        crate::app::node_work::WorkSource::Coverage(update.version),
                        stage,
                    );
                    self.node_work.advance(node_id, fraction);
                }
                if let Some(node_id) = update.finished_node.take() {
                    self.node_work.finish(
                        node_id,
                        crate::app::node_work::WorkSource::Coverage(update.version),
                    );
                }
            }
            if is_current {
                let style = if self.coverage_run.has_received_first_chunk_for_version {
                    self.coverage_display.visual_style.as_mut()
                } else {
                    self.coverage_display.pending_coverage_visual_style.as_mut()
                };
                if let Some(style) = style {
                    style.apply_grid_resolution(update.grid_resolution_m);
                }
                for phase in update.phases.drain(..) {
                    self.coverage_run.phases.apply(phase);
                }
                // Retire the on-screen coverage only once the new version
                // delivers actual results (progress-only updates arrive as soon
                // as computation starts). A finished, complete coverage is kept
                // as the dimmed "stale" layer until its replacement lands; a
                // partial one from a canceled run would flicker, so it is
                // dropped and whatever stale layer we already have stays up.
                if !self.coverage_run.has_received_first_chunk_for_version
                    && (!update.hexes.is_empty() || update.is_finished)
                {
                    // Drop a blur of the previous snapshot before accepting
                    // cells from this run; that worker may still be finishing.
                    self.coverage_display.visual_rx = None;
                    self.coverage_display.visual_owner_colors = None;
                    if !self
                        .coverage_display
                        .rf_3d_publication
                        .tracks_visual(&self.coverage_display.visual_cancel)
                    {
                        self.coverage_display
                            .visual_cancel
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    let processed = self.coverage_display.processed_coverage_cache.take();
                    if self.coverage_display.cache_complete
                        && !self.coverage_display.cache.is_empty()
                    {
                        self.coverage_display.previous_coverage_cache =
                            std::mem::take(&mut self.coverage_display.cache);
                        self.coverage_display.previous_coverage_mesh_cache.reset();
                        self.coverage_display.previous_coverage_mesh_cache.entry = self
                            .coverage_display
                            .mesh_cache
                            .take_entry()
                            .and_then(|cache| {
                                cache.into_stale(
                                    &self.coverage_display.previous_coverage_cache,
                                    processed.as_ref(),
                                )
                            });
                    } else {
                        self.coverage_display.cache = std::sync::Arc::new(Vec::new());
                        self.coverage_display.mesh_cache.reset();
                    }
                    self.coverage_display.visual_style =
                        self.coverage_display.pending_coverage_visual_style.take();
                    self.coverage_run.display_preview = update.is_preview;
                    std::sync::Arc::make_mut(&mut self.coverage_display.filter_points).clear();
                    self.coverage_display.filter_revision =
                        self.coverage_display.filter_revision.wrapping_add(1);
                    self.coverage_display.cache_complete = false;
                    self.coverage_run.has_received_first_chunk_for_version = true;
                    let adaptive = &mut self.coverage_run.adaptive;
                    adaptive
                        .published_ranges
                        .clone_from(&adaptive.expanded_ranges);
                    self.drag_preview_published(update.version);
                }
                if !update.is_finished {
                    self.coverage_run.node_progress = crate::jobs::coverage_progress_after(
                        self.coverage_run.node_progress,
                        (update.processed_units, update.total_units),
                    );
                    if !update.hexes.is_empty() {
                        std::sync::Arc::make_mut(&mut self.coverage_display.filter_points).extend(
                            update.hexes.iter().filter_map(|cell| {
                                if cell.polygon.is_empty() || cell.unavailable_offline {
                                    return None;
                                }
                                let (lat, lon) = cell.center();
                                Some((lat, lon, cell.snr_db as f32))
                            }),
                        );
                        self.coverage_display.filter_revision =
                            self.coverage_display.filter_revision.wrapping_add(1);
                        std::sync::Arc::make_mut(&mut self.coverage_display.cache)
                            .append(&mut update.hexes);
                    }
                } else {
                    self.coverage_run.is_calculating_coverage = false;
                    self.coverage_run.phases.finish();
                    self.coverage_display.cache_complete = true;
                    self.coverage_display.previous_coverage_cache = std::sync::Arc::new(Vec::new());
                    self.coverage_display.previous_coverage_mesh_cache.reset();
                    if !update.is_preview
                        && let Some(timing) = update.timing
                    {
                        self.coverage_run.eta.observe(timing);
                    }
                    if update.solved_new_coverage {
                        self.graph_display.node_sort_scores.invalidate();
                        // A selection change starts a new run, so this current
                        // run's selection is the one on screen.
                        self.network_document
                            .coverage_solved(self.coverage_workspace().selected_nodes);
                    }
                    if let Some(best_colors) = update.best_unit_node_colors.take() {
                        self.coverage_display.best_unit_node_colors.clear();
                        for (node_id, rgba) in best_colors {
                            self.coverage_display.best_unit_node_colors.insert(
                                node_id,
                                egui::Color32::from_rgba_unmultiplied(
                                    rgba.0, rgba.1, rgba.2, rgba.3,
                                ),
                            );
                        }
                    }
                    self.coverage_display.best_unit_adjacency =
                        update.best_unit_adjacency.take().unwrap_or_default();

                    if !update.is_preview {
                        if self
                            .coverage_display
                            .rf_3d_publication
                            .run_palette_changed(update.version, &self.active_best_unit_palette())
                        {
                            self.prepare_coverage_recolor();
                        }
                        self.coverage_display.rf_3d_publication.accept(
                            self.network_document.epoch,
                            update.version,
                            self.coverage_display.cache.is_empty(),
                            self.coverage_display
                                .visual_style
                                .map(|style| style.resolution_m),
                        );
                        if !self.coverage_run.canceled {
                            self.coverage_reports.coverage_finished(
                                &update,
                                update.grid_resolution_m.or_else(|| {
                                    self.coverage_display
                                        .visual_style
                                        .map(|style| style.resolution_m)
                                }),
                            );
                        }
                        self.coverage_display.free_space_centers = std::sync::Arc::new(
                            update.free_space_centers.take().unwrap_or_default(),
                        );
                        self.coverage_display.population = None;
                        self.start_coverage_population_calculation(ctx);

                        // Automatically fetch population tiles for countries covering the network/coverage
                        let pop_mgr = self.population_manager.clone();
                        let bounds = defer_population_prefetch_bounds(
                            self.coverage_display.cache.clone(),
                            self.mesh.node_list_source(),
                        );

                        rayon::spawn(move || {
                            let bounds_opt = bounds();
                            let countries = if let Some(ref b) = bounds_opt {
                                crate::engine::population::country_codes_for_bounds(b)
                            } else {
                                // No cells and no nodes to locate: default to the USA tile.
                                vec!["USA"]
                            };
                            for country in countries {
                                pop_mgr.fetch_tile_for_country(country);
                            }
                        });
                    }
                    self.trigger_visual_processing(ctx);
                }
            }
            if counts_as_hex_work {
                hex_updates += 1;
            } else {
                progress_updates += 1;
            }
            if finished_current {
                if !update.is_preview {
                    self.continue_adaptive_coverage(ctx);
                }
                break;
            }
        }

        if hex_updates >= COVERAGE_UPDATES_PER_FRAME
            || progress_updates >= COVERAGE_PROGRESS_UPDATES_PER_FRAME
            || self.coverage_display.hover.needs_publication_frame()
        {
            ctx.request_repaint();
        }

        self.coverage_display
            .rf_3d_publication
            .poll(self.network_document.epoch);
        if let Some(rx) = &self.coverage_display.visual_rx
            && let Ok(result) = rx.try_recv()
        {
            if let Some(raw) = result.recolored {
                let previous = std::mem::replace(&mut self.coverage_display.cache, raw);
                rayon::spawn(move || drop(previous));
            }
            self.coverage_display.visual_owner_colors = None;
            self.coverage_display.processed_coverage_cache = Some(result.processed);
            self.coverage_display.mesh_cache.invalidate();
            self.coverage_display.visual_rx = None;
        }
    }

    fn drain_site_export(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.site_scan.export_rx {
            let mut disconnected = false;
            for received in 0..256 {
                if received == 255 {
                    ctx.request_repaint();
                }
                match rx.try_recv() {
                    Ok(msg) => self.site_scan.export_status = Some(msg),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                self.site_scan.export_rx = None;
            }
        }
    }

    fn drain_site_results(&mut self, ctx: &egui::Context) {
        for index in 0..8 {
            let Some(mut update) = self
                .amateur
                .render_view
                .take_site_update(&self.site_scan.rx)
            else {
                break;
            };
            if index == 7 {
                ctx.request_repaint();
            }
            // A constrained job is transactional. Keep the previous evidence
            // while screening and publish only a complete, current snapshot.
            if let Some(pending) = &self.site_scan.site_workbench.pending {
                if update
                    .assumptions
                    .as_ref()
                    .and_then(|s| s.placement.as_ref())
                    .is_some_and(|report| !report.terrain_current(&self.terrain_manager))
                    || !pending
                        .input
                        .current(&self.site_settings.placement, &self.vectors.overlays)
                {
                    self.site_scan.version = self.site_scan.version.wrapping_add(1);
                    self.site_scan
                        .cancel_flag
                        .store(self.site_scan.version, std::sync::atomic::Ordering::Relaxed);
                    (self.site_scan.tx, self.site_scan.rx) = crate::site_results::latest_channel();
                    self.site_scan.site_workbench.pending = None;
                    self.site_scan.start_time = None;
                    self.site_scan.scan_assumptions = self.site_scan.completed_assumptions.clone();
                    self.site_scan.status =
                        "Placement or terrain inputs changed. Run the scan again.".into();
                    break;
                }
                if !update.is_finished {
                    update.snapshot = None;
                    update.results.clear();
                } else if let Some(pending) = self.site_scan.site_workbench.pending.take() {
                    if let Some(crate::app::SiteFinderPhase::Failed(error)) = &update.phase {
                        self.site_scan.start_time = None;
                        self.site_scan.status = error.clone();
                        self.site_scan.scan_assumptions =
                            self.site_scan.completed_assumptions.clone();
                        continue;
                    }
                    if !self.site_scan.scan_is_overlay {
                        self.site_scan.site_workbench.shortlist.clear();
                        self.site_scan.highlighted_site = None;
                        self.site_scan.overlay_results = Default::default();
                        self.site_scan.overlay_baseline = 0;
                        self.site_scan.scan_coverage = pending.coverage;
                        let old =
                            std::mem::replace(&mut self.site_scan.water_snapshot, pending.water);
                        rayon::spawn(move || drop(old));
                    }
                }
            }
            let overlay_changed =
                update.is_finished || update.snapshot.is_some() || !update.results.is_empty();
            if overlay_changed {
                self.invalidate_site_rankings();
            }
            let is_overlay_scan = self.site_scan.scan_is_overlay;
            let mut failure = None;
            if let Some(phase) = update.phase.take() {
                match phase {
                    crate::app::SiteFinderPhase::LocatingCandidates => {
                        self.site_scan.status =
                            "Locating eligible candidates from cached water data…".into();
                    }
                    crate::app::SiteFinderPhase::WaitingForTerrain(estimate) => {
                        self.site_scan.progress = 0.0;
                        self.site_scan.status = format!(
                            "Waiting for terrain data. {}",
                            estimate.site_finder_message()
                        );
                    }
                    crate::app::SiteFinderPhase::Evaluating(started) => {
                        // Terrain acquisition is not scan throughput. Start
                        // timing only when cell evaluation can actually begin.
                        self.site_scan.start_time = Some(started);
                        self.site_scan.status =
                            "Terrain ready. Starting Site Finder evaluation…".to_string();
                    }
                    crate::app::SiteFinderPhase::Failed(error) => {
                        failure = Some(error);
                    }
                }
            }
            if failure.is_some()
                && is_overlay_scan
                && update.evaluated_cells == 0
                && update.snapshot.is_none()
                && update.results.is_empty()
            {
                self.site_scan.status = failure.unwrap_or_default();
                self.site_scan.start_time = None;
                self.site_scan.suppression_work.cancel();
                self.request_site_suppression(
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                    ctx,
                );
                continue;
            }
            if !update.is_finished
                && let Some(assumptions) = update.assumptions.take()
            {
                self.site_scan.scan_assumptions = Some(Arc::new(assumptions));
            }
            if update.is_finished {
                if let Some(snapshot) = update.snapshot.take() {
                    if is_overlay_scan {
                        self.site_scan.overlay_results = snapshot;
                    } else {
                        self.site_scan.results = snapshot;
                    }
                } else if is_overlay_scan {
                    // Replace only this scan's streamed portion; earlier
                    // overlay levels and the base grid stay put.
                    std::sync::Arc::make_mut(&mut self.site_scan.overlay_results)
                        .truncate(self.site_scan.overlay_baseline);
                    std::sync::Arc::make_mut(&mut self.site_scan.overlay_results)
                        .append(&update.results);
                } else {
                    self.site_scan.results =
                        std::sync::Arc::new(std::mem::take(&mut update.results).into());
                }
                self.site_scan.completed_assumptions =
                    update.assumptions.take().map(Arc::new).or_else(|| {
                        failure
                            .is_none()
                            .then(|| self.site_scan.scan_assumptions.clone())
                            .flatten()
                    });
                if failure.is_some() && self.site_scan.completed_assumptions.is_none() {
                    self.site_scan.scan_assumptions = None;
                }
                self.site_scan.display_suppression = self
                    .site_scan
                    .completed_assumptions
                    .as_ref()
                    .map(|snapshot| crate::site_export::SiteScoreDisplay {
                        radius: snapshot.cluster_radius,
                        jealousy: snapshot.cluster_jealousy,
                    });
            } else if let Some(snapshot) = update.snapshot.take() {
                if is_overlay_scan {
                    self.site_scan.overlay_results = snapshot;
                } else {
                    self.site_scan.results = snapshot;
                }
            } else if !update.results.is_empty() {
                if is_overlay_scan {
                    std::sync::Arc::make_mut(&mut self.site_scan.overlay_results)
                        .append(&update.results);
                } else {
                    std::sync::Arc::make_mut(&mut self.site_scan.results).append(&update.results);
                }
            }
            if overlay_changed {
                // Retain the last completed overlays while streamed results
                // are prepared for the next view in the background.
                self.site_display.render_revision =
                    self.site_display.render_revision.wrapping_add(1);
            }
            if let Some(error) = failure {
                self.site_scan.status = error;
                self.site_scan.start_time = None;
                self.site_scan.suppression_work.cancel();
                self.request_site_suppression(
                    self.site_settings.cluster_radius,
                    self.site_settings.jealousy,
                    ctx,
                );
                continue;
            }
            if update.total_cells > 0 {
                self.site_scan.progress = update.evaluated_cells as f32 / update.total_cells as f32;
                let elapsed = self
                    .site_scan
                    .start_time
                    .map(|i| i.elapsed().as_secs_f64())
                    .unwrap_or(1.0)
                    .max(0.1);
                let rate = update.evaluated_cells as f64 / elapsed;
                // Remember real Full quality CPU throughput for this session once enough
                // time has elapsed. Skip existing-coverage-filtered scans because skipped
                // samples inflate cells/sec relative to an unfiltered scan.
                if update.evaluated_cells > 0
                    && elapsed >= 1.0
                    && let Some(saved) = self.site_scan.scan_assumptions.as_deref()
                    && saved.backend == "cpu"
                    && saved.coverage_cutoff_db.is_none()
                    && saved.target_points.is_none()
                {
                    let key = crate::app::ui::site_finder_window::SiteFinderWorkloadKey {
                        model: saved.propagation.model,
                        use_land_cover: saved.use_land_cover_clutter,
                        grade_by_population: saved.grade_by_population,
                        factor_in_ambient_noise: saved.factor_in_noise,
                        atmospheric_noise: saved.factor_in_noise
                            && saved.ambient_noise.atmospheric.is_some(),
                        target_count: None,
                    };
                    crate::app::ui::site_finder_window::record_observed_site_throughput(
                        &mut self.site_scan.observed_rates,
                        key,
                        rate,
                    );
                }
                let remaining_cells = update.total_cells.saturating_sub(update.evaluated_cells);
                let remaining_secs = remaining_cells as f64 / rate.max(0.01);
                let mins = (remaining_secs / 60.0) as u32;
                let secs = (remaining_secs % 60.0) as u32;
                self.site_scan.status = format!(
                    "Evaluated {} / {} cells (ETA {:02}:{:02})",
                    update.evaluated_cells, update.total_cells, mins, secs
                );
            }
            if update.is_finished {
                self.site_scan.progress = 1.0;
                self.site_scan.status = site_completion_status(
                    self.site_scan.completed_assumptions.as_deref(),
                    self.site_scan.results.is_empty() && self.site_scan.overlay_results.is_empty(),
                );
                self.site_scan.start_time = None;
                // Replaced scan rows invalidate any earlier display update.
                self.site_scan.suppression_work.cancel();

                if self.site_scan.current_recursion
                    < self
                        .site_scan
                        .completed_assumptions
                        .as_ref()
                        .filter(|s| {
                            s.placement
                                .as_ref()
                                .is_none_or(|p| p.settings.hosts.is_none())
                        })
                        .map_or(0, |snapshot| snapshot.refinement_depth)
                {
                    self.site_scan.current_recursion += 1;

                    // Seed the next level from the scan that just finished,
                    // using post-suppression scores so the seeds are distinct
                    // local best sites rather than ten near-identical
                    // neighbors from the same plateau.
                    let sorted_results = std::mem::take(&mut update.refinement_seeds);

                    // Each parent becomes a nested seven-cell cluster (one
                    // center plus six immediate neighbors). Dedupe children
                    // where adjacent parent clusters overlap. The half-size
                    // child resolution derives from the finished scan, not
                    // from the Evaluation Resolution slider, which recursion
                    // must not modify.
                    let parent_res = self.site_scan.scan_resolution_m;
                    let child_res =
                        parent_res * crate::engine::site_finder::SUBDIVISION_RESOLUTION_RATIO;
                    let mut seen = std::collections::HashSet::new();
                    let mut next_points = Vec::new();
                    // Only the ten best seeds are refined, to bound the next level's size.
                    for res in sorted_results.iter().take(10) {
                        for (lat, lon) in
                            crate::engine::site_finder::subdivide_hex(res.lat, res.lon, parent_res)
                        {
                            if seen.insert(crate::engine::site_finder::latlon_to_hex_global(
                                lat, lon, child_res,
                            )) {
                                next_points.push((lat, lon));
                            }
                        }
                    }

                    let mode = self
                        .site_scan
                        .completed_assumptions
                        .as_ref()
                        .and_then(|snapshot| snapshot.scan_mode().ok());
                    if let Some(mode) = mode
                        && !next_points.is_empty()
                    {
                        self.start_site_finder(ctx, mode, Some(next_points), Some(child_res));
                    }
                }
                // Earlier tiers may have been displayed with other suppression
                // values. Refresh every retained tier after the final scan.
                if self.site_scan.start_time.is_none() {
                    self.request_site_suppression(
                        self.site_settings.cluster_radius,
                        self.site_settings.jealousy,
                        ctx,
                    );
                }
            }
        }
    }

    fn drain_site_downloads(&mut self, ctx: &egui::Context) {
        if self.site_scan.progress < 1.0
            && self.site_scan.start_time.is_some()
            && !self
                .site_scan
                .status
                .starts_with("Locating eligible candidates")
            && !self
                .site_scan
                .status
                .starts_with("Waiting for terrain data")
        {
            let waiting_downloads = self
                .downloads
                .snapshot
                .iter()
                .filter(|download| {
                    download.trigger == crate::engine::download_tracker::DownloadTrigger::SiteFinder
                        && download.status
                            != crate::engine::download_tracker::DownloadStatus::Failed
                })
                .count();
            if waiting_downloads > 0 {
                self.site_scan.status = format!(
                    "Waiting for terrain data: {waiting_downloads} Site Finder tile download{} still in progress.",
                    if waiting_downloads == 1 {
                        " is"
                    } else {
                        "s are"
                    }
                );
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn placement_fix1_empty_target_keeps_rf_and_placement_explanations() {
        use crate::engine::site_finder::{
            SiteTargetDirection, TargetPointsAssumptions, TargetScoringMode, constraints::*,
        };
        let mut saved = crate::engine::site_assumptions::test_snapshot();
        let input = PlacementInput::capture(
            &PlacementSettings {
                kits: Some(1),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let rules = PlacementRules::compile(&input, &|| false).unwrap();
        let mut report = PlacementReport::new(&input, &rules);
        report.record(rules.evaluate(&SiteFacts::new(0., 0., 4.)));
        saved.placement = Some(report);
        for (margin, detail) in [
            (None, "unavailable target path data"),
            (Some(5.), "below minimum fade margin"),
        ] {
            saved.target_points = Some(TargetPointsAssumptions {
                direction: SiteTargetDirection::Downlink,
                mode: TargetScoringMode::Balanced,
                min_fade_margin_db: margin,
                targets: Vec::new(),
            });
            saved.data_availability = format!("0 of 1 candidates qualified. 1 {detail}");
            let status = super::site_completion_status(Some(&saved), true);
            assert!(
                status.contains(detail) && status.contains("1 passed"),
                "{status}"
            );
        }
    }
    #[test]
    fn frame_batch_defers_backlog_without_reordering_or_waiting_for_close() {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for id in 0..130 {
            tx.send(id).unwrap();
        }
        let mut received = Vec::new();
        for expected in [64, 64, 2, 0] {
            let batch = super::frame_batch(Some(&rx), &ctx);
            assert_eq!(batch.len(), expected);
            received.extend(batch);
        }
        assert_eq!(received, (0..130).collect::<Vec<_>>());
        drop(tx);
        assert!(super::frame_batch(Some(&rx), &ctx).is_empty());
    }
}
