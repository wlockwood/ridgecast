use super::*;

impl RidgeCastApp {
    /// Queues `write` on `queue`, where a newer request for the same file replaces an older
    /// pending one. `write` runs on the save worker, not the UI thread; its outcome comes back as
    /// `IoMessage::SettingsSaveFinished`, tagged with a generation so stale results are ignorable.
    pub(super) fn queue_settings_save<F>(
        &mut self,
        kind: crate::app::SettingsSaveKind,
        queue: &'static LatestConfigSave,
        write: F,
    ) where
        F: FnOnce() -> std::io::Result<()> + Send + 'static,
    {
        let generation = self.settings_save_state.begin(kind);
        let tx = self.io_tx.clone();
        queue.schedule(move || {
            let result = write().map_err(|error| crate::save_diagnostics::diagnose(&error));
            if let Err(error) = &result {
                eprintln!("Failed to save {}: {error}", kind.label());
            }
            if let Some(tx) = tx {
                let _ = tx.send(crate::app::IoMessage::SettingsSaveFinished(
                    kind, generation, result,
                ));
            }
        });
    }

    pub(super) fn queue_window_config_save(&mut self, cfg: WindowConfig) {
        self.queue_settings_save(
            crate::app::SettingsSaveKind::WindowConfig,
            &WINDOW_CONFIG_SAVE,
            move || {
                let content = serde_json::to_vec(&cfg)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("window_config.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn save_local_sources(&mut self) {
        self.invalidate_link_profile_sources();
        self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
        let sources = self.land_cover_config.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::LocalSources,
            &LOCAL_SOURCES_SAVE,
            move || {
                let content = serde_json::to_vec_pretty(&sources).map_err(std::io::Error::other)?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("landcover_sources.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn refresh_propagation_results(&mut self, ctx: &egui::Context) {
        self.link_inspection.preview_link_eval = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.selected_link_details = None;
        self.invalidate_site_rankings();
        self.site_scan.suppression_work.cancel();
        self.site_display.vector_work.cancel();
        self.site_display.raster_work.cancel();
        if self.site_scan.start_time.take().is_some() {
            self.site_scan.version = self.site_scan.version.wrapping_add(1);
            self.site_scan
                .cancel_flag
                .store(self.site_scan.version, std::sync::atomic::Ordering::SeqCst);
            (self.site_scan.tx, self.site_scan.rx) = crate::site_results::latest_channel();
        }
        self.site_scan.status = "Propagation inputs changed. Run a new scan.".into();
        self.site_scan.results = Arc::new(Default::default());
        self.site_scan.overlay_results = Arc::new(Default::default());
        self.site_scan.completed_assumptions = None;
        self.site_scan.site_workbench.shortlist.clear();
        self.site_scan.highlighted_site = None;
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
    }
    pub(crate) fn set_work_offline(&mut self, offline: bool) {
        if self.starter.is_some() && !offline {
            self.error_dialog = Some(
                "Choose New Network or open another project to leave the offline starter.".into(),
            );
            return;
        }
        self.terrain_manager.set_downloads_offline(offline);
        self.save_terrain_config();
    }

    pub(crate) fn save_terrain_config(&mut self) {
        if self.starter.is_some() {
            return;
        }
        self.invalidate_link_profile_sources();
        let config = self.terrain_manager.config();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Terrain,
            &TERRAIN_CONFIG_SAVE,
            move || {
                let json = serde_json::to_vec_pretty(&config)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("terrain_config.json"),
                    &json,
                )
            },
        );
    }

    pub(crate) fn save_map_settings(&mut self) {
        if self.starter.is_some() {
            return;
        }
        let settings = crate::app::config::MapSettings {
            show_layers_drawer: self.layers.show_layers_drawer,
            layers_drawer_pinned: self.layers.layers_drawer_pinned,
            base_map: self.map_manager.base_map,
            terrain_blend_mode: self.layers.terrain_blend_mode,
            terrain_opacity: self.layers.terrain_opacity,
            show_terrain_overlay: self.layers.show_srtm_options,
            land_cover_blend_mode: self.layers.land_cover_blend_mode,
            land_cover_opacity: self.layers.land_cover_opacity,
            show_land_cover_overlay: self.layers.show_land_cover_overlay,
            coverage_blend_mode: self.coverage_settings.blend_mode,
            coverage_opacity: self.coverage_settings.opacity,
            dsm_blend_mode: self.layers.dsm_blend_mode,
            dsm_overlay_opacity: self.layers.dsm_overlay_opacity,
            dsm_draw_mode: self.layers.dsm_draw_mode,
            show_dsm_overlay: self.layers.show_dsm_overlay,

            show_amateur_overlay: self.amateur.show_overlay,
            auto_geocode_amateur: self.amateur.auto_geocode,
            amateur_color_mode: self.amateur.color_mode,
            show_amateur_callsigns: self.amateur.show_callsigns,
            shortname_max_len: self.shortname.max_len,
            shortname_fallback: self.shortname.fallback,
            shortname_region: self.shortname.region.clone(),
            guide_auto_show: self.guides.map_guide_auto_show,
            node_guide_auto_show: self.guides.node_guide_auto_show,
            tool_guide_auto_show: self.guides.tool_guide_auto_show.clone(),
            show_independent_paths: self.graph_display.show_independent_paths,
        };
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Map,
            &MAP_SETTINGS_SAVE,
            move || crate::app::config::save_map_settings(settings),
        );
    }

    pub(crate) fn save_unit_system(&mut self) {
        let units = self.unit_system;
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Units,
            &UNIT_SYSTEM_SAVE,
            move || crate::app::config::save_unit_system(units),
        );
    }

    pub(crate) fn save_interface_preferences(&mut self) {
        let prefs = self.interface_preferences.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::InterfacePreferences,
            &INTERFACE_PREFERENCES_SAVE,
            move || crate::app::config::save_interface_preferences(&prefs),
        );
    }

    /// Switches the active interface mode while preserving saved project data and closing
    /// advanced-only windows or transient overlays when entering a simpler surface level.
    pub(crate) fn set_interface_mode(
        &mut self,
        mode: crate::app::InterfaceMode,
        ctx: &egui::Context,
    ) {
        let mut preferences = self.interface_preferences.clone();
        preferences.set_mode(mode);
        self.apply_interface_preferences(preferences, ctx);
    }

    /// Closes windows and docks that only Experimental mode offers. Their
    /// drafts and the project's saved settings are left alone.
    fn close_experimental_tools(&mut self) {
        self.channel_planner.open = false;
        self.portfolios.open = false;
        self.field_log.open = false;
        self.waev_comparison.open = false;
        self.viewshed.close_experimental();
        if self.packet_delivery.traffic_active() {
            self.packet_delivery.close_traffic();
        }
        self.close_experimental_analysis();
    }

    pub(crate) fn apply_interface_preferences(
        &mut self,
        preferences: crate::app::config::InterfacePreferences,
        ctx: &egui::Context,
    ) {
        let previous_coverage_question = self.effective_coverage_merge_mode();
        self.interface_preferences = preferences;
        self.show_basic_mode_notice = false;
        self.save_interface_preferences();

        if !self
            .surface_level(crate::app::UiSurface::MenuBar)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.show_performance_window = false;
            self.layers.show_terrain_settings_window = false;
            self.layers.show_land_cover_settings = false;
            self.radio_settings.show_ambient_noise_window = false;
            self.coverage_display.show_best_unit_palette_window = false;
            self.link_display.window_open = false;
            self.node_import.show_node_sources_window = false;
            self.amateur.show_window = false;
            self.repeater_path.open = false;
            self.offline_area.open = false;
            self.local_data.open = false;
            self.task_readiness.open = false;
            self.height_study.show_impact = false;
            if self.tile_manager.active {
                self.set_tile_manager_mode(false, ctx);
            }
        }

        if !self.experimental_enabled() {
            self.close_experimental_tools();
        }

        if !self
            .surface_level(crate::app::UiSurface::MapViewport)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.neighbor_filter = None;
            self.amateur.selected.clear();
            self.amateur.candidate_links.clear();
        }

        if !self
            .surface_level(crate::app::UiSurface::CoveragePanel)
            .allows(crate::app::InterfaceLevel::Advanced)
        {
            self.coverage_settings.flash_test_node_until = None;
        }
        if self.effective_coverage_merge_mode() != previous_coverage_question
            && (!self.coverage_display.cache.is_empty()
                || !self.selection.selected_nodes.is_empty())
        {
            self.trigger_coverage_for_comparison(ctx);
        }

        ctx.request_repaint();
    }

    /// Changes the display preference. Distance and height controls convert on edit.
    pub(crate) fn apply_unit_system(&mut self, units: crate::app::units::UnitSystem) {
        let was_first_launch = self.show_first_launch_units;
        if self.unit_system == units && !was_first_launch {
            return;
        }
        self.unit_system = units;
        self.show_first_launch_units = false;
        self.save_unit_system();
        if was_first_launch {
            self.save_interface_preferences();
        }
    }

    pub(crate) fn site_finder_settings(&self) -> crate::app::config::SiteFinderSettings {
        crate::app::config::SiteFinderSettings {
            radio: self.site_settings.radio.clone(),
            exclude_fully_water: self.site_settings.exclude_fully_water,
            guide_auto_show: self.guides.site_finder_guide_auto_show,
            resolution_m: self.site_scan.resolution_m,
            recursion: self.site_settings.recursion,
            opacity: self.site_display.opacity,
            blend_mode: self.site_display.blend_mode,
            jealousy: self.site_settings.jealousy,
            cluster_radius: self.site_settings.cluster_radius,
            use_land_cover: self.site_settings.use_land_cover,
            grade_by_population: self.site_settings.objective
                == crate::engine::site_assumptions::SiteScoringObjective::Population,
            scoring_objective: Some(self.site_settings.objective),
            target_scoring_mode: self.site_settings.target_scoring_mode,
            target_direction: self.site_settings.target_direction,
            target_min_fade_margin_enabled: self.site_settings.target_min_fade_margin_enabled,
            target_min_fade_margin_db: self.site_settings.target_min_fade_margin_db,
            factor_in_ambient_noise: self.site_settings.factor_in_ambient_noise,
            water_weight: self.site_settings.water_weight,
            coastline_attenuation: self.site_settings.coastline_attenuation,
            water_coastline_distance_km: self.site_settings.water_coastline_distance_km,
            sample_mode: self.site_settings.sample_mode,
            skip_existing_coverage: self.site_settings.skip_existing_coverage,
            existing_coverage_threshold: self.site_settings.existing_coverage_threshold,
        }
    }

    /// The SNR at or above which Site Finder treats a point as already served,
    /// or `None` when scans should not filter against existing coverage.
    pub(crate) fn site_finder_coverage_cutoff(&self) -> Option<f64> {
        self.site_settings.skip_existing_coverage.then(|| {
            self.site_settings.existing_coverage_threshold.cutoff_db(
                self.mesh.config.snr_color_good,
                self.mesh.config.snr_color_fair,
                self.mesh.config.snr_color_marginal,
            )
        })
    }

    /// Existing coverage for a Site Finder scan to filter against. Only the
    /// shared point list is cloned here; binning happens on the scan worker.
    pub(crate) fn site_finder_existing_coverage(
        &self,
    ) -> Option<crate::engine::site_finder::ExistingCoverageSource> {
        let cutoff_db = self.site_finder_coverage_cutoff()?;
        let source = self.current_full_coverage()?;
        Some(crate::engine::site_finder::ExistingCoverageSource {
            points: self.coverage_display.filter_points.clone(),
            resolution_m: source.grid_resolution_m.max(10.0),
            cutoff_db,
        })
    }

    pub(crate) fn save_site_finder_settings(&mut self) {
        let settings = self.site_finder_settings();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::SiteFinder,
            &SITE_FINDER_SETTINGS_SAVE,
            move || crate::app::config::save_site_finder_settings(settings),
        );
    }

    pub(crate) fn save_population_sources(&mut self) {
        self.invalidate_link_profile_sources();
        let sources = self.population_manager.sources();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::PopulationSources,
            &POPULATION_SOURCES_SAVE,
            move || crate::app::config::save_population_sources(&sources),
        );
    }

    pub(crate) fn save_cache_budgets(&mut self, budgets: crate::engine::disk_cache::CacheBudgets) {
        self.cache_budget_state.pending_budgets = Some(budgets);
        self.queue_settings_save(
            crate::app::SettingsSaveKind::CacheBudgets,
            &CACHE_BUDGETS_SAVE,
            move || crate::app::config::save_cache_budgets(budgets),
        );
    }

    /// Reads the saved cache budgets on a worker and reports them via `CacheBudgetsLoaded`.
    /// Until that arrives, `new` leaves cache eviction off so default limits cannot evict data.
    pub(super) fn load_cache_budgets_async(&mut self, ctx: &egui::Context) {
        let Some(tx) = self.io_tx.clone() else {
            return;
        };
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let activation = crate::app::config::load_cache_budget_activation();
            if let Some(warning) = &activation.warning {
                eprintln!("Failed to load geodata cache budgets: {warning}");
            }
            let _ = tx.send(crate::app::IoMessage::CacheBudgetsLoaded(activation));
            ctx.request_repaint();
        });
    }

    pub(crate) fn cache_directory_pending(&self) -> bool {
        self.settings_save_state
            .pending
            .contains(&crate::app::SettingsSaveKind::CacheDirectory)
    }

    pub(super) fn cache_source_revisions(&self) -> (u64, u64) {
        (
            self.terrain_manager.local_source_store().revision(),
            self.land_cover_manager.worldcover_configuration_revision(),
        )
    }

    /// Prepares the target and its registered rasters before changing the active layout.
    pub(crate) fn prepare_cache_directory(&mut self) {
        if self.starter.is_some() {
            self.error_dialog = Some("Leave the starter to change the cache directory.".into());
            return;
        }
        if self.cache_directory_pending() || !self.local_data.ready_for_cache_change() {
            return;
        }
        let value = self.custom_cache_dir.clone();
        let source_revisions = self.cache_source_revisions();
        let terrain_config = self.terrain_manager.config();
        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let worldcover_sources = self.land_cover_config.worldcover_sources.clone();
        let population_sources = self.population_manager.sources();
        let generation = self
            .settings_save_state
            .begin(crate::app::SettingsSaveKind::CacheDirectory);
        let tx = self.io_tx.clone();
        CACHE_DIRECTORY_SAVE.schedule(move || {
            let cache_override = if value.trim().is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(value.trim()))
            };
            let layout = crate::app::config::CacheLayout::resolve(cache_override.as_deref());
            let result = (|| {
                layout
                    .prepare_directories()
                    .map_err(|error| crate::save_diagnostics::diagnose(&error))?;
                let terrain_manager = Arc::new(
                    terrain
                        .prepare_cache_replacement(layout.terrain.clone(), terrain_config)
                        .map_err(|error| format!("Registered elevation sources: {error}"))?,
                );
                let land_cover_manager = Arc::new(
                    land_cover
                        .prepare_cache_replacement(layout.land_cover.clone(), &worldcover_sources)
                        .map_err(|error| format!("Registered categorical crop sources: {error}"))?,
                );
                let population_manager =
                    Arc::new(crate::engine::population::PopulationManager::with_sources(
                        Some(layout.population.clone()),
                        population_sources,
                    ));
                Ok(crate::app::PreparedCacheLayout {
                    layout,
                    target: value,
                    source_revisions,
                    terrain_manager,
                    land_cover_manager,
                    population_manager,
                })
            })();
            if let Err(error) = &result {
                eprintln!("Failed to apply cache directory: {error}");
            }
            if let Some(tx) = tx {
                let _ = tx.send(crate::app::IoMessage::CacheDirectoryPrepared(
                    generation, result,
                ));
            }
        });
    }

    /// Re-queues the save for `kind` after a failure, rebuilding it from current app state.
    pub(crate) fn retry_settings_save(&mut self, kind: crate::app::SettingsSaveKind) {
        match kind {
            crate::app::SettingsSaveKind::Map => self.save_map_settings(),
            crate::app::SettingsSaveKind::Units => self.save_unit_system(),
            crate::app::SettingsSaveKind::InterfacePreferences => self.save_interface_preferences(),
            crate::app::SettingsSaveKind::SiteFinder => self.save_site_finder_settings(),
            crate::app::SettingsSaveKind::LinkProfile => self.save_link_profile_settings(),
            crate::app::SettingsSaveKind::Terrain => self.save_terrain_config(),
            crate::app::SettingsSaveKind::PopulationSources => self.save_population_sources(),
            crate::app::SettingsSaveKind::CacheBudgets => self.save_cache_budgets(
                self.cache_budget_state
                    .repair_budgets
                    .unwrap_or_else(crate::engine::disk_cache::budgets),
            ),
            crate::app::SettingsSaveKind::CacheDirectory => self.prepare_cache_directory(),
            crate::app::SettingsSaveKind::Propagation => self.save_propagation_settings(),
            crate::app::SettingsSaveKind::BestUnitPalette => self.save_best_unit_palette(),
            crate::app::SettingsSaveKind::NodeSources => self.save_node_sources(),
            crate::app::SettingsSaveKind::WindowConfig => {
                self.queue_window_config_save(WindowConfig {
                    width: self.window.last_window_width,
                    height: self.window.last_window_height,
                    maximized: self.window.last_window_maximized,
                })
            }
            crate::app::SettingsSaveKind::RecentNetworks => self.save_recent_networks(),
            crate::app::SettingsSaveKind::LocalSources => self.save_local_sources(),
        }
    }

    /// The Best Unit palette to color with, guaranteed non-empty.
    ///
    /// The editor keeps at least one entry, so the fallback only covers a hand-edited config.
    pub(crate) fn active_best_unit_palette(&self) -> Vec<Rgba> {
        if self.coverage_display.best_unit_palette.is_empty() {
            BEST_UNIT_PALETTE.to_vec()
        } else {
            self.coverage_display.best_unit_palette.clone()
        }
    }

    pub(crate) fn save_best_unit_palette(&mut self) {
        let palette = self.coverage_display.best_unit_palette.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::BestUnitPalette,
            &BEST_UNIT_PALETTE_SAVE,
            move || crate::app::config::save_best_unit_palette(&palette),
        );
    }

    pub(crate) fn save_node_sources(&mut self) {
        let sources = self.node_import.node_sources.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::NodeSources,
            &NODE_SOURCES_SAVE,
            move || {
                let content = serde_json::to_vec_pretty(&sources)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                crate::app::config::write_settings_atomically(
                    std::path::Path::new("node_sources.json"),
                    &content,
                )
            },
        );
    }

    pub(crate) fn save_propagation_settings(&mut self) {
        if self.starter.is_some() {
            return;
        }
        let settings = self.radio_settings.propagation_settings.clone();
        self.queue_settings_save(
            crate::app::SettingsSaveKind::Propagation,
            &PROPAGATION_SETTINGS_SAVE,
            move || crate::app::config::save_propagation_settings(&settings),
        );
    }

    /// Re-colors the coverage already on the map with the current palette.
    ///
    /// Owner assignments come from the boundary graph the last Best Unit run left behind, so the
    /// result matches what a recalculation would produce without re-running propagation. Coverage
    /// restored from a saved file has no boundary graph; those hexes keep the colors they were
    /// saved with until the next calculation.
    pub(crate) fn apply_best_unit_palette(&mut self, ctx: &egui::Context) {
        if self.coverage_display.best_unit_palette.is_empty() {
            self.coverage_display.best_unit_palette = BEST_UNIT_PALETTE.to_vec();
        }

        // Streaming cells use their run's palette. The terminal publication rebases them onto
        // the latest palette after the worker supplies the complete owner adjacency.
        if self.coverage_display.cache_complete
            && !self.coverage_run.display_preview
            && self.prepare_coverage_recolor()
        {
            self.trigger_visual_processing(ctx);
        }
    }

    pub(super) fn prepare_coverage_recolor(&mut self) -> bool {
        if self.coverage_display.best_unit_node_colors.is_empty() {
            return false;
        }

        // Every owner the last run colored is a key here, including those the boundary graph
        // omits because their coverage never touches another owner's.
        let owner_ids: Vec<crate::graph::models::NodeId> = self
            .coverage_display
            .best_unit_node_colors
            .keys()
            .cloned()
            .collect();
        let palette = self.active_best_unit_palette();
        let recolored = assign_best_unit_colors_from_adjacency(
            owner_ids,
            &self.coverage_display.best_unit_adjacency,
            &palette,
        );

        self.coverage_display.best_unit_node_colors.clear();
        for (node_id, rgba) in &recolored {
            self.coverage_display.best_unit_node_colors.insert(
                *node_id,
                egui::Color32::from_rgba_unmultiplied(rgba.0, rgba.1, rgba.2, rgba.3),
            );
        }

        self.coverage_display.visual_owner_colors = Some(Arc::new(recolored));
        true
    }
}
