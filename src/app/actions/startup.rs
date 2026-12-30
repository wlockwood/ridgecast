//! The event loop stays responsive while one startup worker prepares settings,
//! cache directories, local services and GPU resources.
use super::*;
use std::sync::mpsc::{Receiver, TryRecvError};

type Ready = (Box<RidgeCastApp>, Option<WindowConfig>);

struct Desktop {
    pending: Receiver<Ready>,
    cancel: Arc<AtomicBool>,
    active: Option<Box<RidgeCastApp>>,
    failed: bool,
    from_invitation: bool,
}

fn valid_size(cfg: WindowConfig) -> bool {
    [cfg.width, cfg.height]
        .into_iter()
        .all(|v| (1.0..=65_536.).contains(&v))
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl eframe::App for Desktop {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.active.is_none() && !self.failed {
            match self.pending.try_recv() {
                Ok((mut app, window)) => {
                    if let Some(cfg) = window {
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                            cfg.width, cfg.height,
                        )));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(cfg.maximized));
                    }
                    if self.from_invitation {
                        app.open_shared_network_form();
                    }
                    self.active = Some(app);
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
                Err(TryRecvError::Disconnected) => self.failed = true,
            }
        }
        if let Some(app) = &mut self.active {
            app.logic(ctx, frame)
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(app) = &mut self.active {
            app.ui(ui, frame)
        } else {
            ui.centered_and_justified(|ui|{
                if self.failed {
                    ui.label("RidgeCast could not finish startup. Close the window and check the application log.");
                } else {
                    ui.label("Opening RidgeCast…");
                }
            });
        }
    }

    fn on_exit(&mut self) {
        if let Some(app) = &mut self.active {
            app.on_exit()
        }
    }
}

impl RidgeCastApp {
    pub(crate) fn start(
        cc: &eframe::CreationContext<'_>,
        from_invitation: bool,
    ) -> Result<Box<dyn eframe::App>, Box<dyn std::error::Error + Send + Sync>> {
        crate::app::ui::fonts::install(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let render = cc.wgpu_render_state.clone();
        let (sender, pending) = std::sync::mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = cancel.clone();
        std::thread::Builder::new()
            .name("ridgecast-startup".into())
            .spawn(move || {
                if let Some(result) = Self::prepare(&ctx, render.as_ref(), &stopped) {
                    let _ = sender.send(result);
                }
                ctx.request_repaint();
            })?;
        Ok(Box::new(Desktop {
            pending,
            cancel,
            active: None,
            failed: false,
            from_invitation,
        }))
    }

    #[cfg(test)]
    pub(crate) fn prepare_test_desktop(ctx: &egui::Context) -> Box<Self> {
        crate::app::ui::fonts::install(ctx);
        Self::prepare(ctx, None, &AtomicBool::new(false)).unwrap().0
    }

    fn prepare(
        ctx: &egui::Context,
        render: Option<&eframe::egui_wgpu::RenderState>,
        cancel: &AtomicBool,
    ) -> Option<Ready> {
        let check = || (!cancel.load(Ordering::Acquire)).then_some(());
        check()?;
        // Load the custom cache directory from the stable per-user config
        // location (migrating the old working-directory file when present).
        let start_time_cache = std::time::Instant::now();
        let custom_cache_dir = match crate::app::config::load_cache_directory() {
            Ok(Some(value)) => value,
            Ok(None) => String::new(),
            Err(err) => {
                eprintln!("Failed to load cache directory setting: {}", err);
                String::new()
            }
        };
        if !custom_cache_dir.trim().is_empty() {
            println!(
                "[Timing] Loaded cache directory setting from disk (took {} ms)",
                start_time_cache.elapsed().as_millis()
            );
        }
        let cache_override = if custom_cache_dir.trim().is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(custom_cache_dir.trim()))
        };
        let cache_layout = crate::app::config::CacheLayout::resolve(cache_override.as_deref());
        let cache_startup_error = cache_layout
            .prepare_directories()
            .map(|()| {
                // Budget settings load on the I/O worker. Keep eviction off
                // until that result confirms the user's saved limits.
                cache_layout.activate_with_budgets(Default::default());
            })
            .err()
            .map(|error| {
                format!(
                    "Could not prepare cache directory {}: {error}",
                    cache_layout.root.display()
                )
            });
        println!("Using cache root {}", cache_layout.root.display());
        check()?;
        let mut amateur = AmateurUiState::new(Some(&cache_layout.root));

        let map_3d_support = if let Some(render_state) = render {
            crate::app::gpu_diagnostics::install(render_state);
            crate::map::blend::install(render_state);
            crate::map::scene_3d::render::install(render_state)
                .map(|()| render_state.device.limits().max_texture_dimension_2d)
        } else {
            Err("3D requires the WGPU renderer.".into())
        };
        check()?;
        let map_settings = match crate::app::config::load_map_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::app::config::MapSettings::default(),
            Err(err) => {
                eprintln!("Failed to load map settings: {}", err);
                crate::app::config::MapSettings::default()
            }
        };
        let has_existing_data = crate::app::config::has_existing_application_data();
        let (unit_system, show_first_launch_units) = match crate::app::config::load_unit_system() {
            Ok(Some(units)) => (units, false),
            Ok(None) => (crate::app::units::UnitSystem::Metric, !has_existing_data),
            Err(error) => {
                eprintln!("Failed to load display units: {error}");
                (crate::app::units::UnitSystem::Metric, false)
            }
        };
        let (interface_preferences, show_basic_mode_notice) =
            crate::app::config::resolve_startup_interface_preferences(
                crate::app::config::load_interface_preferences(),
                has_existing_data,
            );
        amateur.show_overlay = map_settings.show_amateur_overlay;
        amateur.auto_geocode = map_settings.auto_geocode_amateur;
        amateur.color_mode = map_settings.amateur_color_mode;
        amateur.show_callsigns = map_settings.show_amateur_callsigns;
        let mut map_manager = MapManager::new(
            ctx.clone(),
            Some(cache_layout.map_tiles.clone()),
            map_settings.base_map,
        );

        // The startup network is loaded after construction through the I/O
        // channel, keeping file reads and YAML parsing out of the first frame.
        let mesh = MeshNetwork::new();

        let recent_networks = match crate::app::config::load_recent_networks() {
            Ok(Some(networks)) => networks,
            Ok(None) => Vec::new(),
            Err(err) => {
                eprintln!("Failed to load recent networks: {err}");
                Vec::new()
            }
        };

        let site_finder_settings = match crate::app::config::load_site_finder_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::app::config::SiteFinderSettings::default(),
            Err(err) => {
                eprintln!("Failed to load Site Finder settings: {}", err);
                crate::app::config::SiteFinderSettings::default()
            }
        };

        let propagation_settings = match crate::app::config::load_propagation_settings() {
            Ok(Some(settings)) => settings,
            Ok(None) => crate::engine::propagation::PropagationSettings::default(),
            Err(err) => {
                eprintln!("Failed to load propagation settings: {err}");
                crate::engine::propagation::PropagationSettings::default()
            }
        };
        let (propagation_settings, p1812_recovery) = propagation_settings.restored_for_desktop();
        let p1812_draft = propagation_settings.p1812_complete.clone();
        crate::engine::propagation::configure(propagation_settings.clone());

        // A saved palette that somehow ended up empty falls back to the built-in one; the
        // coloring pass requires at least one entry.
        let best_unit_palette = match crate::app::config::load_best_unit_palette() {
            Ok(Some(palette)) if !palette.is_empty() => palette,
            Ok(_) => BEST_UNIT_PALETTE.to_vec(),
            Err(err) => {
                eprintln!("Failed to load Best Unit palette: {}", err);
                BEST_UNIT_PALETTE.to_vec()
            }
        };

        let (cov_tx, cov_rx) = std::sync::mpsc::sync_channel(COVERAGE_CHANNEL_CAPACITY);
        let (site_tx, site_rx) = crate::site_results::latest_channel();
        // Restore the terrain source selection from the last run; fall back to
        // defaults (10m S3 mirror) on first run or an unreadable file.
        check()?;
        let terrain_config = crate::config::read_preferences("terrain_config.json")
            .ok()
            .and_then(|c| {
                serde_json::from_str::<crate::engine::terrain::TerrainManagerConfig>(&c).ok()
            });
        let terrain_manager = Arc::new(match terrain_config {
            Some(cfg) => {
                println!("[Timing] Loaded terrain_config.json from disk");
                TerrainManager::with_config(Some(cache_layout.terrain.clone()), cfg)
            }
            None => TerrainManager::new(Some(cache_layout.terrain.clone())),
        });

        let land_cover_manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            cache_layout.land_cover.clone(),
        )));
        land_cover_manager.preload_cached_tiles();

        let population_sources = match crate::app::config::load_population_sources() {
            Ok(Some(sources)) => sources,
            Ok(None) => crate::engine::geodata_sources::default_population_sources(),
            Err(error) => {
                eprintln!("Failed to load population source preferences: {error}");
                crate::engine::geodata_sources::default_population_sources()
            }
        };
        let population_manager =
            Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(cache_layout.population.clone()),
                population_sources,
            ));
        population_manager.preload_cached_tiles();

        let water_vector = Arc::new(crate::map::water_vector::WaterVectorService::new(
            cache_layout.root.clone(),
            crate::app::repaint_wake(ctx),
        ));
        map_manager.srtm_tiles = Some(
            crate::map::srtm::SrtmTiles::new(terrain_manager.clone(), ctx.clone())
                .with_land_cover(land_cover_manager.clone())
                .with_water(water_vector.clone()),
        );
        map_manager.land_cover_tiles = Some(crate::map::landcover::LandCoverTiles::new(
            land_cover_manager.clone(),
            ctx.clone(),
        ));
        map_manager.dsm_tiles = Some(crate::map::dsm::DsmTiles::new(ctx.clone()));

        check()?;
        let (gpu_tx, gpu_rx) = std::sync::mpsc::channel();
        if !cfg!(test) {
            crate::engine::gpu::GpuEngine::spawn_initialization(gpu_tx);
        }

        let start_time_win = std::time::Instant::now();
        let mut win_config = None;
        if let Ok(content) = crate::config::read_preferences("window_config.json")
            && let Ok(cfg) = serde_json::from_str::<WindowConfig>(&content)
            && valid_size(cfg)
        {
            win_config = Some(cfg);
            println!(
                "[Timing] Loaded window_config.json from disk (took {} ms)",
                start_time_win.elapsed().as_millis()
            );
        }

        let (io_tx, io_rx) = std::sync::mpsc::channel();
        let (link_eval_tx, link_eval_rx) = std::sync::mpsc::channel();
        let coverage_hex_resolution_m = mesh.config.coverage_hex_resolution_m;
        let coverage_range_m = mesh.config.coverage_range_m;

        let mut app = Self {
            map_manager,
            terrain_manager,
            mesh,
            amateur,
            peak_search: Default::default(),
            population_manager,
            ambient_noise_population_data_revision: 0,
            shortname: crate::graph::models::ShortnameSettings {
                // The slider's range; a hand-edited file cannot go outside it.
                max_len: map_settings.shortname_max_len.clamp(2, 20),
                fallback: map_settings.shortname_fallback,
                region: map_settings.shortname_region.clone(),
            },
            map_terrain_queries: Default::default(),
            county_glow: Default::default(),
            fit_coverage_job: None,
            updates: crate::app::updates::UpdaterUi::default(),
            view_mode: ViewMode::Global,
            node_icon_view: NodeIconView::ConnectivityHealth,
            neighbor_filter: None,
            show_settings_window: false,
            unit_system,
            show_first_launch_units,
            interface_preferences,
            show_basic_mode_notice,
            current_network_path: None,
            last_window_title: crate::app::window_title(None),
            starter: None,
            loading_starter: None,
            network_document: Default::default(),
            document_save: Default::default(),
            online_networks: Default::default(),
            menu_files: Default::default(),
            node_health: Default::default(),
            prewarm_gate: Default::default(),
            network_close_rx: None,
            source_tests: crate::app::source_tests::SourceTests::default(),
            web_map_export: Default::default(),
            azimuth_targets: Default::default(),
            clipboard_tasks: Default::default(),
            project_bundle: Default::default(),
            local_data: Default::default(),
            task_readiness: Default::default(),
            node_name_view: NodeNameView::FullNames,
            link_view_mode: LinkViewMode::FadeMargin,
            link_display: Default::default(),
            custom_cache_dir: custom_cache_dir.trim().to_string(),
            active_cache_root: cache_layout.root.clone(),
            water_vector,
            global_snr_threshold: 0.0,
            link_sort_mode: LinkSortMode::Distance,
            node_sort_mode: NodeSortMode::Alphabetical,
            recent_networks,
            height_study: Default::default(),
            node_work: Default::default(),
            show_calculation_dialog: false,
            calculations_stopped: false,
            io_tx: Some(io_tx),
            io_rx: Some(io_rx),
            dragging_node: None,
            lasso_points: None,
            show_new_network_confirm: false,
            show_delete_nodes_confirm: None,
            compaction_warning_dismissed: false,
            show_systems_manager: false,
            error_dialog: cache_startup_error,
            settings_save_state: Default::default(),
            cache_budget_state: crate::app::CacheBudgetState {
                loading: true,
                ..Default::default()
            },
            use_gpu_acceleration: false, // Initially false until loaded
            gpu_engine: None,
            gpu_engine_rx: Some(gpu_rx),
            performance: crate::performance::PerformanceService::new(crate::app::repaint_wake(ctx)),
            show_performance_window: false,
            visible_bounds: None,
            map_viewport_size: None,
            viewshed: Default::default(),
            map_3d: crate::app::ui::map_3d::Map3dState::new(
                map_3d_support,
                cache_layout.map_tiles.clone(),
            ),
            tile_manager: crate::app::ui::tile_manager::TileManagerState::default(),
            offline_area: crate::app::offline_area::OfflineArea::default(),
            land_cover_manager: land_cover_manager.clone(),
            land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
            analysis: crate::app::ui::analysis_panel::AnalysisUiState::default(),
            coverage_reports: Default::default(),
            packet_delivery: Default::default(),
            field_log: Default::default(),
            waev_comparison: Default::default(),
            repeater_path: Default::default(),
            show_about_window: false,
            selection: crate::app::state::Selection {
                selected_nodes: std::collections::HashSet::new(),
                prev_selected_nodes: std::collections::HashSet::new(),
                selected_node_recency: Vec::new(),
                prev_selected_hams: std::collections::HashSet::new(),
            },
            node_edit: crate::app::state::NodeEditing {
                editing_node: None,
                bulk_editing_nodes: None,
                node_edit_baseline: None,
                node_attribute_edit: None,
                systems_edit_baseline: None,
                node_editor_new_group_draft: String::new(),
            },
            link_inspection: crate::app::state::LinkInspection {
                evaluate_link: None,
                hovered_link: None,
                hovered_link_is_preview: false,
                selected_link: None,
                selected_link_eval: None,
                preview_link_eval: None,
                link_eval_rx: Some(link_eval_rx),
                link_eval_tx,
                link_eval_pending: std::collections::HashMap::new(),
                selected_link_details: None,
                selected_link_details_rx: None,
                selected_link_details_pending: None,
            },
            profile: crate::app::state::LinkProfile {
                job: None,
                status: String::new(),
                snapshot: None,
                generation: 0,
                accepted_token: None,
                ui: Default::default(),
                settings: crate::config::load_link_profile_settings()
                    .unwrap_or_else(|error| {
                        eprintln!("Could not load Link Profile settings: {error}");
                        None
                    })
                    .unwrap_or_default(),
                export_rx: None,
                export_status: String::new(),
                identity: None,
                failed: false,
                solve_height_identity: None,
                height_solve_request: None,
                height_proposal: None,
                height_proposal_rx: None,
                solve_height_state: crate::app::solve_height::SolveHeightState::default(),
            },
            ruler: crate::app::state::Ruler {
                points: Vec::new(),
                anchor_press: None,
                profile: None,
                profile_rx: None,
                profile_cancel: None,
                profile_revision: 0,
                profile_pending_revision: None,
                profile_visible: false,
            },
            map_menu: crate::app::state::MapMenu {
                target_node: None,
                target_link: None,
                target_link_is_preview: false,
                target_result: None,
                site_pending: false,
                pointer_pos: None,
                location: None,
                hovered_coverage: Default::default(),
            },
            graph_display: crate::app::state::GraphDisplay {
                centrality_cache: std::collections::HashMap::new(),
                site_score_cache: NodeSiteScoreCaches::default(),
                independent_paths: Default::default(),
                show_independent_paths: map_settings.show_independent_paths,
                hop_distance_cache: Default::default(),
                graph_color_cache: Default::default(),
                connectivity_cache: Default::default(),
                node_rows: Default::default(),
                node_sort_scores: Default::default(),
                circle_cache: Default::default(),
                range_ring_cache: Default::default(),
            },
            gis: crate::app::state::GisExport {
                show_gis_export_dialog: false,
                geojson_link_dialog: None,
                options: crate::app::gis_export::GisExportOptions::default(),
                rx: None,
                status: None,
                control: Default::default(),
            },
            vectors: crate::app::state::VectorLayers {
                overlays: Vec::new(),
                import: Default::default(),
                render: Default::default(),
            },
            radio_settings: crate::app::state::RadioSettings {
                propagation_settings,
                p1812_draft,
                p1812_recovery,
                show_fade_margin_window: false,
                show_network_frequency_window: false,
                frequency_draft: None,
                show_ambient_noise_window: false,
            },
            history: crate::app::state::History {
                undo_stack: Vec::new(),
                redo_stack: Vec::new(),
            },
            link_run: crate::app::state::LinkRun {
                rx: None,
                cancel: None,
                ambient_noise_results: Default::default(),
                site_score_rx: None,
                link_phases: Default::default(),
                is_calculating: false,
                links_superseded: false,
                progress: 0.0,
                start_time: None,
                status: String::new(),
                link_lidar_storage: std::sync::Arc::new(std::sync::Mutex::new(None)),
            },
            coverage_run: crate::app::state::CoverageRunState {
                adaptive: Default::default(),
                tx: cov_tx,
                rx: cov_rx,
                cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                pending_coverage_update: None,
                active_coverage_version: 0,
                request_preview: false,
                display_preview: false,
                canceled: false,
                backend: Default::default(),
                run_algorithm: CoverageAlgorithm::RadialSweep,
                eta: Default::default(),
                node_progress: (0, 0),
                start_time: None,
                is_calculating_coverage: false,
                phases: Default::default(),
                lidar_storage: std::sync::Arc::new(std::sync::Mutex::new(None)),
                has_received_first_chunk_for_version: true,
                pending_coverage_request: None,
                pending_coverage_terrain: None,
            },
            coverage_display: crate::app::state::CoverageDisplay {
                population: None,
                population_rx: None,
                population_data_revision: 0,
                free_space_centers: Default::default(),
                cache: std::sync::Arc::new(Vec::new()),
                visual_style: None,
                pending_coverage_visual_style: None,
                cache_mgr: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::engine::coverage_cache::CoverageCache::new(&cache_layout.root),
                )),
                filter_points: std::sync::Arc::new(Vec::new()),
                filter_revision: 0,
                best_unit_node_colors: std::collections::HashMap::new(),
                best_unit_adjacency: std::collections::HashMap::new(),
                best_unit_palette,
                show_best_unit_palette_window: false,
                mesh_cache: Default::default(),
                hover: Default::default(),
                previous_coverage_cache: std::sync::Arc::new(Vec::new()),
                processed_coverage_cache: None,
                rf_3d_publication: Default::default(),
                visual_rx: None,
                visual_owner_colors: None,
                visual_cancel: Default::default(),
                previous_coverage_mesh_cache: Default::default(),
                cache_complete: true,
            },
            coverage_settings: crate::app::state::CoverageSettings {
                edit_baseline: None,
                algorithm: CoverageAlgorithm::VertexGrid,
                all_sites: false,
                workspace_ready: false,
                test_node: crate::coverage_workspace::default_coverage_test_node(),
                mode: CoverageMode::TxCoverage,
                hex_resolution_m: coverage_hex_resolution_m,
                range_m: coverage_range_m,
                merge_mode: CoverageMergeMode::MaxFadeMargin,
                opacity: map_settings.coverage_opacity,
                blend_mode: map_settings.coverage_blend_mode,
                angular_resolution_deg: 1.0,
                blur_radius: 1,
                use_patterns: false,
                min_cluster_size: 1,
                flash_test_node_until: None,
            },
            groups: crate::app::state::GroupEditing {
                show_node_groups_window: false,
                groups_edit_baseline: None,
                new_group_name_draft: String::new(),
                node_group_editor: Default::default(),
                new_group_color_enabled: true,
                new_group_color_draft: crate::graph::models::NodeGroup::DEFAULT_COLORS[0],
                node_group_filter: crate::app::NodeGroupFilter::All,
                node_list_group_by_group: false,
            },
            imports: crate::app::state::NetworkImports {
                file_import_group_target: Default::default(),
                online_import_group_target: Default::default(),
                node_import_report: None,
                show_rm_warnings: None,
                rm_import_collisions: None,
                rm_import_no_changes: None,
                network_merge_report: None,
                migration_warning: None,
            },
            guides: crate::app::state::Guides {
                site_finder_guide_auto_show: site_finder_settings.guide_auto_show,
                map_guide: crate::app::ui::companion_guide::CompanionGuide::new("map", "guide"),
                map_guide_auto_show: map_settings.guide_auto_show,
                node_guide: crate::app::ui::companion_guide::CompanionGuide::new("node", "guide"),
                node_guide_auto_show: map_settings.node_guide_auto_show,
                tool_guides: Default::default(),
                tool_guide_auto_show: map_settings.tool_guide_auto_show,
            },
            site_scan: crate::app::state::SiteScan {
                water_snapshot: Default::default(),
                show_site_finder_window: false,
                site_workbench: Default::default(),
                suppression_work: Default::default(),
                display_suppression: None,
                scan_coverage: None,
                scan_assumptions: None,
                completed_assumptions: None,
                results_revision: 0,
                top_sites: Default::default(),
                hover_index: Default::default(),
                results: std::sync::Arc::new(Default::default()),
                overlay_results: std::sync::Arc::new(Default::default()),
                overlay_baseline: 0,
                scan_is_overlay: false,
                scan_resolution_m: site_finder_settings.resolution_m,
                observed_rates: Vec::new(),
                terrain_estimate: None,
                terrain_estimate_rx: None,
                terrain_estimate_generation: Arc::new(AtomicU64::new(0)),
                terrain_estimate_version: 0,
                export_rx: None,
                export_control: Default::default(),
                export_status: None,
                import_epoch: 0,
                import_rx: None,
                highlighted_site: None,
                progress: 0.0,
                status: "Ready".to_string(),
                population_ui: Default::default(),
                start_time: None,
                resolution_m: site_finder_settings.resolution_m,
                current_recursion: 0,
                tx: site_tx,
                rx: site_rx,
                version: 0,
                cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                show_results_overlay: true,
            },
            portfolios: Default::default(),
            channel_planner: Default::default(),
            site_settings: crate::app::state::SiteSettings {
                placement: Default::default(),
                exclude_fully_water: site_finder_settings.exclude_fully_water,
                radio: site_finder_settings.radio.clone(),
                show_resolution_preview: true,
                recursion: site_finder_settings.recursion,
                skip_existing_coverage: site_finder_settings.skip_existing_coverage,
                existing_coverage_threshold: site_finder_settings.existing_coverage_threshold,
                jealousy: site_finder_settings.jealousy,
                use_land_cover: site_finder_settings.use_land_cover,
                objective: site_finder_settings.effective_objective(),
                target_scoring_mode: site_finder_settings.target_scoring_mode,
                target_direction: site_finder_settings.target_direction,
                target_min_fade_margin_enabled: site_finder_settings.target_min_fade_margin_enabled,
                target_min_fade_margin_db: site_finder_settings.target_min_fade_margin_db,
                factor_in_ambient_noise: site_finder_settings.factor_in_ambient_noise,
                water_weight: site_finder_settings.water_weight,
                coastline_attenuation: site_finder_settings.coastline_attenuation,
                water_coastline_distance_km: site_finder_settings.water_coastline_distance_km,
                cluster_radius: site_finder_settings.cluster_radius,
                sample_mode: site_finder_settings.sample_mode,
            },
            site_display: crate::app::state::SiteDisplay {
                opacity: site_finder_settings.opacity,
                blend_mode: site_finder_settings.blend_mode,
                raster: None,
                raster_multiply_pixels: None,
                raster_size: [0, 0],
                raster_bounds: None,
                vector_cache: None,
                vector_work: Default::default(),
                raster_work: Default::default(),
                render_revision: 0,
            },
            layers: crate::app::state::MapLayers {
                show_terrain_settings_window: false,
                show_layers_drawer: map_settings.show_layers_drawer,
                layers_drawer_pinned: map_settings.layers_drawer_pinned,
                terrain_blend_mode: map_settings.terrain_blend_mode,
                terrain_opacity: map_settings.terrain_opacity,
                show_srtm_options: map_settings.show_terrain_overlay,
                srtm_options: crate::map::srtm::SrtmRenderOptions::default(),
                show_terrain_status_overlay: true,
                clutter_height_draft: None,
                clutter_density_draft: None,
                show_land_cover_settings: false,
                show_land_cover_overlay: map_settings.show_land_cover_overlay,
                land_cover_blend_mode: map_settings.land_cover_blend_mode,
                land_cover_opacity: map_settings.land_cover_opacity,
                show_dsm_overlay: map_settings.show_dsm_overlay,
                dsm_blend_mode: map_settings.dsm_blend_mode,
                dsm_overlay_opacity: map_settings.dsm_overlay_opacity,
                dsm_draw_mode: map_settings.dsm_draw_mode,
            },
            downloads: crate::app::state::Downloads {
                prefetch_coverage_terrain: true,
                show_download_area_confirm: None,
                show_land_cover_download_area_confirm: None,
                snapshot: Default::default(),
                snapshot_time: None,
                download_area_count_rx: None,
                land_cover_download_area_count_rx: None,
                last_prefetch_poll: None,
                last_terrain_data_version: 0,
                terrain_refresh_pending_since: None,
                show_downloads_dialog: false,
                point_data_check: Default::default(),
                selected_download_id: None,
                selected_download_bounds: None,
            },
            add_node: crate::app::state::AddNodeDialog {
                show_add_node_dialog: false,
                lat: String::new(),
                lon: String::new(),
            },
            bulk_add: crate::app::state::BulkAddDialog {
                group_target: Default::default(),
                show_bulk_add_nodes_dialog: false,
                mode: crate::app::bulk_parse::BulkAddMode::TagPattern,
                pattern: "$lat, $long".to_string(),
                regex: r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)".to_string(),
                regex_options: Default::default(),
                text: String::new(),
                tag_filter: String::new(),
                caret: None,
                regex_caret: None,
                table: Default::default(),
                columns_source: None,
                manager: crate::app::bulk_parse::BulkParseManager::new("$lat, $long"),
                submit: None,
            },
            node_import: crate::app::state::NodeImport {
                node_sources: {
                    let default_sources = ridgecast_engine::node_sources::default_sources();
                    let start_time_src = std::time::Instant::now();
                    if let Ok(data) = crate::config::read_preferences("node_sources.json") {
                        let res = serde_json::from_str(&data).unwrap_or(default_sources);
                        println!(
                            "[Timing] Loaded node_sources.json from disk (took {} ms)",
                            start_time_src.elapsed().as_millis()
                        );
                        res
                    } else {
                        default_sources
                    }
                },
                show_node_sources_window: false,
                source_results: Default::default(),
                filter_regions: String::from("PNW"),
                filter_viewport: false,
                filter_distance: true,
                filter_distance_km: 500.0,
                role_system_repeater: "".to_string(),
                role_system_room: "IGNORE".to_string(),
                role_system_companion: "IGNORE".to_string(),
                role_system_sensor: "IGNORE".to_string(),
                keep_regionless: false,
                importing_nodes: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fetched_nodes: std::sync::Arc::new(std::sync::Mutex::new(None)),
                fetch_error: std::sync::Arc::new(std::sync::Mutex::new(None)),
                status_logs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            },
            window: crate::app::state::WindowState {
                needs_initial_resize: win_config.is_none(),
                last_window_width: win_config.as_ref().map(|c| c.width).unwrap_or(1024.0),
                last_window_height: win_config.as_ref().map(|c| c.height).unwrap_or(768.0),
                last_window_maximized: win_config.as_ref().map(|c| c.maximized).unwrap_or(false),
                window_config_dirty_time: None,
                needs_initial_fit: None,
            },
        };

        if let Some((min_lon, max_lon, min_lat, max_lat)) = app.active_nodes_bounds() {
            app.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            app.window.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
        } else {
            app.map_manager
                .memory
                .center_at(crate::app::default_map_center());
            let _ = app.map_manager.memory.set_zoom(11.0);
        }

        check()?;
        app.amateur.start_bundled_import_if_needed(ctx);
        app.trigger_recalculation(ctx, None);
        app.reset_network_document();
        app.load_startup_network_async();
        app.load_cache_budgets_async(ctx);

        Some((Box::new(app), win_config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_polls_without_waiting_and_handles_worker_exit() {
        use eframe::App;
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let (sender, pending) = std::sync::mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut desktop = Desktop {
            pending,
            cancel: cancel.clone(),
            active: None,
            failed: false,
            from_invitation: false,
        };
        desktop.logic(&ctx, &mut frame);
        assert!(!desktop.failed);
        drop(sender);
        desktop.logic(&ctx, &mut frame);
        assert!(desktop.failed);
        drop(desktop);
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn cancellation_precedes_startup_io_and_invalid_sizes_are_ignored() {
        assert!(
            RidgeCastApp::prepare(&egui::Context::default(), None, &AtomicBool::new(true))
                .is_none()
        );
        for width in [f32::NAN, -1., 0., f32::INFINITY, f32::MAX] {
            assert!(!valid_size(WindowConfig {
                width,
                height: 800.,
                maximized: false
            }));
        }
        assert!(valid_size(WindowConfig {
            width: 1280.,
            height: 720.,
            maximized: true
        }));
    }
}
