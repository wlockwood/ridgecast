use super::{gedtm_settings, source_results};
use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::engine::geodata_sources::{MirrorEndpoint, PopulationSource, PopulationSourceLayout};
use crate::engine::source_probe::{ProbeSource, TerrainProbeKind};
use eframe::egui;

/// Draw arrows directly so their appearance does not depend on font coverage.
fn ordering_button(ui: &mut egui::Ui, enabled: bool, up: bool, label: &str) -> egui::Response {
    let response = ui
        .add_enabled(
            enabled,
            egui::Button::new("").min_size(egui::vec2(20.0, 20.0)),
        )
        .on_disabled_hover_text(if up {
            "This source is already first."
        } else {
            "This source is already last."
        });
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if ui.is_rect_visible(response.rect) {
        let center = response.rect.center();
        let direction = if up { -1.0 } else { 1.0 };
        let tip = center + egui::vec2(0.0, direction * 5.0);
        let stroke = ui.style().interact(&response).fg_stroke;
        ui.painter()
            .line_segment([center - egui::vec2(0.0, direction * 5.0), tip], stroke);
        ui.painter().add(egui::Shape::line(
            vec![
                tip + egui::vec2(-4.0, -direction * 4.0),
                tip,
                tip + egui::vec2(4.0, -direction * 4.0),
            ],
            stroke,
        ));
    }
    response.on_hover_text(label)
}

/// Editable failover list of terrain mirror endpoints, tried top to bottom.
/// Reorders and removals are applied after the loop so indices stay valid mid-draw.
/// Returns true when the list or any endpoint changed.
fn ordered_mirror_endpoint_list(
    ui: &mut egui::Ui,
    id: &str,
    endpoints: &mut Vec<MirrorEndpoint>,
    schema: &str,
    tests: &mut crate::app::source_tests::SourceTests,
    kind: TerrainProbeKind,
) -> bool {
    ui.small(schema);
    let mut changed = false;
    let mut move_item = None;
    let mut remove_item = None;

    for index in 0..endpoints.len() {
        ui.push_id((id, index), |ui| {
            ui.horizontal(|ui| {
                if ordering_button(ui, index > 0, true, "Give this mirror greater preference")
                    .clicked()
                {
                    move_item = Some((index, index - 1));
                }
                if ordering_button(
                    ui,
                    index + 1 < endpoints.len(),
                    false,
                    "Give this mirror less preference",
                )
                .clicked()
                {
                    move_item = Some((index, index + 1));
                }
                if ui
                    .add(egui::Button::new("×").min_size(egui::vec2(20.0, 20.0)))
                    .on_hover_text("Remove this endpoint from the preference list")
                    .clicked()
                {
                    remove_item = Some(index);
                }
                ui.label(format!("{}.", index + 1));
                let endpoint = &mut endpoints[index];
                tests.button(ui, ProbeSource::Terrain(endpoint.clone(), kind));
                if ui
                    .checkbox(&mut endpoint.enabled, "")
                    .on_hover_text(
                        "Include this endpoint when distributing requests or retrying a tile",
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut endpoint.label).desired_width(150.0))
                    .on_hover_text("Short name shown for this mirror")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut endpoint.url_template).desired_width(430.0),
                    )
                    .on_hover_text("Endpoint URL template. Keep the required placeholders intact.")
                    .changed()
                {
                    changed = true;
                }
            });
            tests.status(ui, &ProbeSource::Terrain(endpoints[index].clone(), kind));
        });
    }

    if let Some((from, to)) = move_item {
        endpoints.swap(from, to);
        changed = true;
    }
    if let Some(index) = remove_item {
        endpoints.remove(index);
        changed = true;
    }
    if ui
        .button("Add endpoint")
        .on_hover_text("Add another same-format mirror to this list")
        .clicked()
    {
        endpoints.push(MirrorEndpoint::default());
        changed = true;
    }

    changed
}

/// Editable failover list of population (WorldPop) sources; same contract as
/// `ordered_mirror_endpoint_list`. Returns true when anything changed.
fn ordered_population_source_list(
    ui: &mut egui::Ui,
    sources: &mut Vec<PopulationSource>,
    tests: &mut crate::app::source_tests::SourceTests,
) -> bool {
    ui.small(
        "RidgeCast spreads country downloads across the built-in mirrors, favoring higher entries when they are healthy. Custom sources keep their configured positions. Cached country rasters are reused.",
    );
    let mut changed = false;
    let mut move_item = None;
    let mut remove_item = None;

    for index in 0..sources.len() {
        ui.push_id(("population_source", index), |ui| {
            ui.horizontal(|ui| {
                if ordering_button(ui, index > 0, true, "Give this source greater preference").clicked()
                {
                    move_item = Some((index, index - 1));
                }
                if ordering_button(ui, index + 1 < sources.len(), false, "Give this source less preference").clicked()
                {
                    move_item = Some((index, index + 1));
                }
                if ui
                    .add(egui::Button::new("×").min_size(egui::vec2(20.0, 20.0)))
                    .on_hover_text("Remove this population source from the preference list")
                    .clicked()
                {
                    remove_item = Some(index);
                }
                ui.label(format!("{}.", index + 1));
                let source = &mut sources[index];
                tests.button(ui, ProbeSource::Population(source.clone()));
                if ui
                    .checkbox(&mut source.enabled, "")
                    .on_hover_text("Include this source when distributing requests or retrying a country download")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut source.label).desired_width(150.0))
                    .on_hover_text("Short name shown for this population source")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut source.base_url).desired_width(330.0))
                    .on_hover_text("Base URL for this population source")
                    .changed()
                {
                    changed = true;
                }
                let previous_layout = source.layout;
                let layout_response = egui::ComboBox::from_id_salt("population_layout")
                    .selected_text(source.layout.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::FlatTiff,
                            PopulationSourceLayout::FlatTiff.label(),
                        )
                        .on_hover_text("Requests {base}/{iso3}_ppp_2020_UNadj_constrained.tif.");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::WorldPopDirectory,
                            PopulationSourceLayout::WorldPopDirectory.label(),
                        )
                        .on_hover_text("Requests {base}/{ISO3}/{iso3}_ppp_2020_UNadj_constrained.tif.");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::SourceCooperativeDirectory,
                            PopulationSourceLayout::SourceCooperativeDirectory.label(),
                        )
                        .on_hover_text("Requests {base}/{iso3}/{iso3}_ppp_2020_UNadj_constrained.tif (lowercase country directory).");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::GitHubRelease,
                            PopulationSourceLayout::GitHubRelease.label(),
                        )
                        .on_hover_text("Uses GitHub Release assets below the configured base URL.");
                    });
                layout_response
                    .response
                    .on_hover_text("Choose the path schema supplied by this source.");
                if source.layout != previous_layout {
                    // Multipart 7z only exists for GitHub Release assets.
                    if source.layout != PopulationSourceLayout::GitHubRelease {
                        source.multipart_7z = false;
                    }
                    changed = true;
                }
                if ui
                    .add_enabled(
                        source.layout == PopulationSourceLayout::GitHubRelease,
                        egui::Checkbox::new(&mut source.multipart_7z, "7z parts"),
                    ).on_disabled_hover_text("Select the GitHub Release layout to configure release assets.")
                    .on_hover_text(
                        "For GitHub Release sources, download .7z.001, .7z.002, and later parts, reassemble them, then extract the expected TIFF. Disabled requests a raw TIFF asset instead.",
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            tests.status(ui, &ProbeSource::Population(sources[index].clone()));
        });
    }

    if let Some((from, to)) = move_item {
        sources.swap(from, to);
        changed = true;
    }
    if let Some(index) = remove_item {
        sources.remove(index);
        changed = true;
    }
    if ui
        .button("Add population source")
        .on_hover_text("Add another population source to this list")
        .clicked()
    {
        sources.push(PopulationSource::default());
        changed = true;
    }

    changed
}

impl RidgeCastApp {
    /// Terrain & Geodata Settings: cache root, terrain sources and mirror failover order,
    /// memory budget, and the geodata disk-cache limits.
    ///
    /// Source tests are polled every frame even while the window is closed so results for
    /// removed sources are pruned. Cache scans, eviction and compaction run on the cache
    /// maintenance thread; this window only requests them.
    pub fn show_terrain_settings_window(&mut self, ui: &mut egui::Ui) {
        self.source_tests.poll();
        let config = self.terrain_manager.config();
        let mut sources: Vec<_> =
            config
                .us3dep_s3_mirrors
                .iter()
                .map(|endpoint| ProbeSource::Terrain(endpoint.clone(), TerrainProbeKind::Us3dep10m))
                .chain(config.glo30_mirrors.iter().map(|endpoint| {
                    ProbeSource::Terrain(endpoint.clone(), TerrainProbeKind::Glo30)
                }))
                .chain(
                    self.population_manager
                        .sources()
                        .into_iter()
                        .map(ProbeSource::Population),
                )
                .collect();
        sources.push(ProbeSource::Dynamic3dep);
        self.source_tests.retain_sources(&sources);
        if self.layers.show_terrain_settings_window {
            let mut is_open = true;
            window_layout::fit_to_contents(
                egui::Window::new("Terrain & Geodata Settings")
                .open(&mut is_open)
                .default_width(640.0)
                .min_width(520.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Terrain);
                    ui.label(egui::RichText::new("Application Cache Directory:").strong());
                    let cache_pending = self.cache_directory_pending();
                    let folder_dialog = egui::Id::new("settings-cache-folder");
                    crate::app::ui::enabled_group(ui,!cache_pending,"Wait for the cache directory change to finish before changing the location again.", |ui| ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.custom_cache_dir)
                            .on_hover_text("Custom cache path for elevation data and tile caches (leave empty for default OS cache directory).");
                        if ui
                            .add_enabled(
                                !crate::app::ui::file_dialog::is_pending(ui.ctx(), folder_dialog),
                                egui::Button::new("Browse..."),
                            ).on_disabled_hover_text("Choose a directory or dismiss the open folder picker.")
                            .on_hover_text("Select a folder to use as the cache directory")
                            .clicked()
                        {
                            crate::app::ui::file_dialog::request(ui.ctx(), folder_dialog, || {
                                rfd::FileDialog::new().pick_folder()
                            });
                        }
                        if let Some(Some(path)) = crate::app::ui::file_dialog::take(ui.ctx(), folder_dialog) {
                            self.custom_cache_dir = path.to_string_lossy().into_owned();
                        }
                    }));
                    ui.label("Active cache root:");
                    ui.monospace(self.active_cache_root.display().to_string());
                    ui.small("An empty field uses the default cache folder. Switching folders cancels active downloads.");
                    let local_sources_ready = self.local_data.ready_for_cache_change();
                    if ui.add_enabled(
                        !cache_pending && local_sources_ready && !crate::app::ui::file_dialog::is_pending(ui.ctx(), folder_dialog),
                        egui::Button::new("Apply Cache Folder"),
                    )
                    .on_hover_text("Prepare the selected folder and registered local sources, then switch caches and save the preference.")
                    .on_disabled_hover_text(if cache_pending {
                        "This cache folder is still being applied."
                    } else if !local_sources_ready {
                        "Wait for the current local source operation to finish."
                    } else {
                        "Finish choosing a folder first."
                    })
                    .clicked()
                    {
                        self.prepare_cache_directory();
                    }
                    if self.cache_directory_pending() {
                        let target = (!self.custom_cache_dir.trim().is_empty())
                            .then(|| std::path::Path::new(self.custom_cache_dir.trim()));
                        let target = crate::app::config::CacheLayout::resolve(target);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("Applying {}", target.root.display()));
                        });
                    }
                    if let Some(error) = self.settings_save_state.errors.get(&crate::app::SettingsSaveKind::CacheDirectory) {
                        ui.colored_label(egui::Color32::YELLOW, error);
                    }
                ui.separator();
                ui.heading("Terrain & Mapping");
                ui.label(egui::RichText::new("Map Overlay Behavior:").strong());
                let mut map_settings_changed = false;
                if ui.checkbox(&mut self.layers.show_terrain_status_overlay, "Show Tile Status on Map")
                    .on_hover_text("Outline known terrain tiles on the map: green = loaded, amber = downloading, red = failed, gray = no data available")
                    .changed()
                {
                    map_settings_changed = true;
                }
                if ui.checkbox(&mut self.downloads.prefetch_coverage_terrain, "Prefetch Tiles Near Nodes")
                    .on_hover_text("Prefetch terrain and land-cover tiles within coverage range of non-hidden sites while no calculation is active. This can reduce later download waits but does not guarantee all data is ready.")
                    .changed()
                {
                    map_settings_changed = true;
                }
                if map_settings_changed {
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }

                ui.add_space(4.0);
                ui.label(egui::RichText::new("Terrain Data Sources:").strong());
                let mut config = self.terrain_manager.config();
                let mut config_changed = false;
                let dep_res = config.three_dep_target_resolution_m.round() as i32;
                if ui.checkbox(&mut config.enable_3dep, format!("{}m - USGS 3DEP (dynamic, US)", dep_res)).on_hover_text("High resolution USGS 3DEP dynamic data inside the US. Set the target resolution below.").clicked() {
                    config_changed = true;
                }
                if ui.checkbox(&mut config.enable_3dep_s3_mirror, "10m - USGS 3DEP S3 (US)").on_hover_text("Static 10m USGS tiles on AWS S3: bulk coverage and backup for the dynamic 3DEP service").clicked() {
                    config_changed = true;
                }
                let gedtm = gedtm_settings::show(ui, &mut config, self.unit_system);
                let mut terrain_inputs_committed = gedtm.calculation_inputs_committed();
                if gedtm.changed() {
                    config_changed = true;
                }
                if ui.checkbox(&mut config.enable_glo30, "30 m - Copernicus GLO-30 surface elevation (Global)").on_hover_text("Use Copernicus GLO-30 surface elevation. The heights can include trees and buildings. This source also supplies the surface for the optional modeled clutter fallback.").clicked() {
                    config_changed = true;
                    terrain_inputs_committed = true;
                }
                if ui.checkbox(&mut config.enable_legacy_skadi_fallback, "30m - Legacy SRTM (fallback)").on_hover_text("Legacy Mapzen/Skadi 30-90m SRTM fallback").clicked() {
                    config_changed = true;
                }

                if ui.checkbox(
                    &mut config.ask_to_enable_missing_terrain,
                    crate::app::ui::coverage_terrain::PROMPT_CONTROL,
                ).on_hover_text(
                    "After rendering available coverage, ask whether to enable a disabled terrain dataset to fill missing elevations. Disabling this keeps partial coverage without prompts; it does not enable datasets or downloads.",
                ).changed() {
                    config_changed = true;
                }

                if config.enable_3dep {
                    let mut res = config.three_dep_target_resolution_m;
                    if crate::app::units::height_input(
                        ui,
                        self.unit_system,
                        &mut res,
                        1.0..=30.0,
                        "3DEP Target Res",
                        1.0,
                        "Ground resolution for dynamic 3DEP tiles. Tile size is derived automatically to stay within the service's reliable download limits.",
                    )
                    .changed()
                    {
                        config.three_dep_target_resolution_m = res;
                        config_changed = true;
                    }
                }

                ui.separator();
                let mirror_heading = ui.heading("Mirror Preferences");
                if source_results::take_settings_jump(ui.ctx()) {
                    mirror_heading.scroll_to_me(Some(egui::Align::TOP));
                }
                ui.label(
                    "RidgeCast spreads tile requests across enabled mirrors, with more preference for healthy mirrors near the top. It validates each GeoTIFF before caching it.",
                );
                ui.small("Test checks only the selected source, bypasses cached files, and stops after the first valid sample. Hover a failure for details.");
                egui::CollapsingHeader::new("USGS 3DEP dynamic service")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.label("The dynamic source uses USGS's elevation service rather than static mirrors. A 3 m target requests output spacing; native resolution varies by location.");
                        ui.horizontal(|ui| {
                            self.source_tests.button(ui, ProbeSource::Dynamic3dep);
                            ui.label("USGS 3DEP elevation service");
                        });
                        self.source_tests.status(ui, &ProbeSource::Dynamic3dep);
                    })
                    .header_response
                    .on_hover_text("Show or hide the USGS 3DEP dynamic service details and source test.");
                egui::CollapsingHeader::new("USGS 3DEP 10m mirrors")
                    .default_open(false)
                    .show(ui, |ui| {
                        if ordered_mirror_endpoint_list(
                            ui,
                            "us3dep_s3_mirrors",
                            &mut config.us3dep_s3_mirrors,
                            "Schema: each template must produce one 1 x 1 degree GeoTIFF and include {tile}, such as n48w123.",
                            &mut self.source_tests,
                            TerrainProbeKind::Us3dep10m,
                        ) {
                            config_changed = true;
                        }
                    });
                egui::CollapsingHeader::new("Copernicus GLO-30 mirrors")
                    .default_open(false)
                    .show(ui, |ui| {
                        if ordered_mirror_endpoint_list(
                            ui,
                            "glo30_mirrors",
                            &mut config.glo30_mirrors,
                            "Schema: each template must produce the GLO-30 GeoTIFF. Use {cog} for Copernicus_DSM_COG_10_... names or {cop30} for hosts that omit COG_.",
                            &mut self.source_tests,
                            TerrainProbeKind::Glo30,
                        ) {
                            config_changed = true;
                        }
                    });
                ui.separator();
                let previous_propagation = crate::engine::propagation::settings();
                let propagation_changed = self.lidar_settings_ui(ui, &config);
                ui.separator();
                egui::CollapsingHeader::new("WorldPop population sources")
                    .default_open(false)
                    .show(ui, |ui| {
                        let mut population_sources = self.population_manager.sources();
                        if ordered_population_source_list(ui, &mut population_sources, &mut self.source_tests) {
                            self.population_manager.update_sources(population_sources);
                            self.save_population_sources();
                        }
                    });

                ui.separator();
                ui.heading("Memory & Disk Budgets");
                ui.label(egui::RichText::new("Decoded Tile Memory:").strong());
                let mut automatic = config.automatic_tile_cache();
                let mode_changed = ui.horizontal(|ui| {
                    let auto_changed = ui.radio_value(&mut automatic, true, "Automatic")
                        .on_hover_text("Share up to 20% of physical RAM across decoded terrain and prepared surfaces. Available memory can lower the allowance; idle tiles are trimmed in the background.")
                        .changed();
                    let manual_changed = ui.radio_value(&mut automatic, false, "Manual")
                        .on_hover_text("Use the saved per-source retention budget. Recently accessed terrain tiles may exceed it to prevent repeated decoding.")
                        .changed();
                    auto_changed || manual_changed
                }).inner;
                if mode_changed {
                    config.tile_cache_auto = Some(automatic);
                    config_changed = true;
                }
                if automatic {
                    let memory = crate::engine::decoded_memory::snapshot();
                    let gib = 1024.0 * 1024.0 * 1024.0;
                    ui.label(format!("Combined cache allowance: {:.1} GiB · retained: {:.1} GiB",
                        memory.target_bytes as f64 / gib, memory.resident_bytes as f64 / gib));
                    if memory.total_bytes > 0 {
                        ui.label(format!("Physical RAM: {:.1} GiB · available: {:.1} GiB",
                            memory.total_bytes as f64 / gib, memory.available_bytes as f64 / gib));
                    } else {
                        ui.label("Memory reading unavailable; using a conservative 512 MiB allowance.");
                    }
                    ui.label("Recently accessed terrain and pinned working sets may exceed the allowance.");
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs(5));
                } else {
                    let mut budget_mb = config.tile_cache_budget_mb;
                    ui.horizontal_wrapped(|ui| {
                        for amount in [512, 2_048, 4_096, 8_192] {
                            let gib = amount as f64 / 1024.0;
                            let label = format!("{gib} GiB");
                            if ui.add(egui::Button::selectable(budget_mb == amount, label).frame_when_inactive(true))
                                .on_hover_text(format!("Allow up to {gib} GiB of retained decoded tiles per elevation source."))
                                .clicked()
                            {
                                budget_mb = amount;
                            }
                        }
                    });
                    let previous = budget_mb as f64 / 1024.0;
                    let mut budget_gib = previous;
                    crate::app::ui::numeric_field(
                        ui,
                        "Per-source tile cache",
                        crate::app::ui::number_input(
                            &mut budget_gib,
                            0.5..=crate::engine::terrain::MAX_TILE_CACHE_BUDGET_MB as f64 / 1024.0,
                            0.25,
                            "GiB",
                        ),
                        "Retention allowance for decoded terrain per elevation source. Tiles in active use stay in memory even when they exceed this allowance.",
                    );
                    if budget_gib != previous {
                        budget_mb = (budget_gib * 1024.0).round() as usize;
                    }
                    if budget_mb != config.tile_cache_budget_mb {
                        config.tile_cache_budget_mb = budget_mb;
                        config.tile_cache_auto = Some(false);
                        config_changed = true;
                    }
                    ui.label(format!(
                        "Currently holding {:.1} GiB of decoded tiles across all sources.",
                        self.terrain_manager.tile_cache_bytes() as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }

                if config_changed {
                    self.terrain_manager.update_config(config);
                    self.save_terrain_config();
                    if let Some(ref mut srtm) = self.map_manager.srtm_tiles {
                        srtm.clear_cache();
                    }
                }
                if propagation_changed {
                    self.commit_propagation_settings(ui.ctx(), &previous_propagation);
                } else if terrain_inputs_committed {
                    self.refresh_propagation_results(ui.ctx());
                }

                ui.separator();
                ui.label(egui::RichText::new("Geodata Disk Cache:").strong());
                ui.label(
                    "Caps for downloaded map tiles, terrain, and land cover. When a cap is \
                     exceeded, the least recently used files are deleted in the background \
                     until the cache fits again. Data still in use is never removed.",
                );

                use crate::engine::disk_cache;
                let cache_usage = disk_cache::usage();
                let cache_busy = disk_cache::is_busy();
                let budgets_loading = self.cache_budget_state.loading;
                let repairing_budgets = self.cache_budget_state.warning.is_some();
                let budgets_saving = self
                    .settings_save_state
                    .pending
                    .contains(&crate::app::SettingsSaveKind::CacheBudgets);
                // A successful repair adopts its saved snapshot. Keep a new
                // unfinished draft from being overwritten by that reply.
                let budgets_editable = !(budgets_loading || repairing_budgets && budgets_saving);
                if budgets_loading {
                    ui.label("Loading saved cache limits…");
                }
                if let Some(warning) = &self.cache_budget_state.warning {
                    ui.colored_label(ui.visuals().warn_fg_color, warning);
                    if ui
                        .add_enabled(!budgets_saving, egui::Button::new("Save current budgets")).on_disabled_hover_text("The current cache budgets are being saved.")
                        .on_hover_text(
                            "Replace the unreadable cache-budget configuration with the limits \
                             shown below. Enforcement resumes only after saving succeeds.",
                        )
                        .clicked()
                    {
                        self.save_cache_budgets(
                            self.cache_budget_state
                                .repair_budgets
                                .unwrap_or_else(disk_cache::budgets),
                        );
                    }
                }
                let mut budgets = self
                    .cache_budget_state
                    .repair_budgets
                    .unwrap_or_else(disk_cache::budgets);
                let mut budgets_changed = false;
                // Only a settled value is persisted and enforced: evicting on
                // every frame of a drag would delete data while the user is
                // still dialing the cap in.
                let mut budgets_committed = false;

                // Shared by the per-category rows and the overall row.
                let limit_widget = |ui: &mut egui::Ui, limit_mb: &mut u64| -> egui::Response {
                    let mut gigabytes = *limit_mb as f64 / 1024.0;
                    let response = ui.add_enabled(
                        budgets_editable,
                        crate::app::ui::drag_value(&mut gigabytes)
                            .range(
                                disk_cache::MIN_LIMIT_MB as f64 / 1024.0
                                    ..=disk_cache::MAX_LIMIT_MB as f64 / 1024.0,
                            )
                            .speed(0.25)
                            .max_decimals(2)
                            .suffix(" GB"),
                    ).on_disabled_hover_text("Wait for the budget settings to load or finish saving before adjusting the limit.")
                    .on_hover_text("Maximum disk storage allocated for this cache category before least-recently-used files are evicted.");
                    if response.changed() {
                        *limit_mb = (gigabytes * 1024.0).round() as u64;
                    }
                    response
                };
                let used_label = |usage_bytes: Option<u64>| match usage_bytes {
                    Some(bytes) => disk_cache::format_bytes(bytes),
                    None => "measuring…".to_string(),
                };

                egui::Grid::new("geodata_cache_grid")
                    .num_columns(3)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("");
                        ui.label(egui::RichText::new("Used").strong());
                        ui.label(egui::RichText::new("Limit").strong());
                        ui.end_row();

                        for category in disk_cache::CacheCategory::ALL {
                            ui.label(category.label())
                                .on_hover_text(category.description());
                            ui.monospace(used_label(
                                cache_usage.map(|usage| usage.of(category).bytes),
                            ));
                            ui.horizontal(|ui| {
                                let mut limited =
                                    budgets.category_limit_mb(category).is_some();
                                if ui
                                    .add_enabled(
                                        budgets_editable,
                                        egui::Checkbox::new(&mut limited, ""),
                                    ).on_disabled_hover_text("Wait for the budget settings to load or finish saving before changing limits.")
                                    .on_hover_text("Cap this category on its own")
                                    .changed()
                                {
                                    budgets.set_category_limit_mb(
                                        category,
                                        limited.then(|| {
                                            disk_cache::suggested_limit_mb(category)
                                        }),
                                    );
                                    budgets_changed = true;
                                    budgets_committed = true;
                                }
                                match budgets.category_limit_mb(category) {
                                    Some(mut limit_mb) => {
                                        let response = limit_widget(ui, &mut limit_mb);
                                        if response.changed() {
                                            budgets.set_category_limit_mb(
                                                category,
                                                Some(limit_mb),
                                            );
                                            budgets_changed = true;
                                        }
                                        if response.drag_stopped() || response.lost_focus() {
                                            budgets_committed = true;
                                        }
                                    }
                                    None => {
                                        ui.weak("No limit");
                                    }
                                }
                            });
                            ui.end_row();
                        }

                        if let Some(unclaimed) =
                            cache_usage.map(|usage| usage.unclaimed).filter(|u| u.files > 0)
                        {
                            ui.label("Other data").on_hover_text(
                                "Files in the cache folder that belong to no category, such as \
                                 the amateur license database. Measured so this total matches \
                                 the folder on disk, but never deleted automatically.",
                            );
                            ui.monospace(disk_cache::format_bytes(unclaimed.bytes));
                            ui.weak("Never evicted");
                            ui.end_row();
                        }

                        ui.label(egui::RichText::new("Total").strong());
                        let total_used = ui.monospace(used_label(cache_usage.map(|usage| {
                            usage.total_bytes() + usage.unclaimed.bytes
                        })));
                        if let Some(usage) = cache_usage {
                            total_used.on_hover_text(format!(
                                "{} cached files",
                                usage.total_files()
                            ));
                        }
                        // There is deliberately no overall cap: eviction is per category, so
                        // one cache can never evict another category's data.
                        ui.weak("Sum of the caps above").on_hover_text(
                            "Caps apply per category only, so filling one cache never evicts \
                             data from another.",
                        );
                        ui.end_row();
                    });

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!cache_busy, egui::Button::new("Refresh")).on_disabled_hover_text("A cache operation is in progress. Wait for it to finish before refreshing.")
                        .on_hover_text("Re-measure the cache on disk")
                        .clicked()
                    {
                        disk_cache::request_scan();
                    }
                    if ui
                        .add_enabled(
                            !cache_busy && !budgets_loading && !repairing_budgets,
                            egui::Button::new("Evict now"),
                        ).on_disabled_hover_text("Finish any active cache operation and load or repair the saved budgets first.")
                        .on_hover_text("Remove older cache files to meet the limits above. Removed data may need downloading or recalculation.")
                        .clicked()
                    {
                        disk_cache::request_eviction();
                    }
                    if ui
                        .add_enabled(!cache_busy, egui::Button::new("Compact")).on_disabled_hover_text("Wait for the active cache operation to finish before compacting.")
                        .on_hover_text(
                            "Rewrite cached elevation tiles compressed, in the background. \
                             Deletes nothing and typically reclaims about two thirds of the \
                             terrain cache. Newly downloaded tiles are already compressed.",
                        )
                        .clicked()
                    {
                        disk_cache::request_compaction();
                    }
                    ui.menu_button("Clear cache…", |ui| {
                        if ui
                            .button("Everything")
                            .on_hover_text(
                                "Clear every cache category listed here. Saved networks are kept. Reusing the data may require downloads or recalculation.",
                            )
                            .clicked()
                        {
                            disk_cache::request_clear(None);
                            ui.close();
                        }
                        for category in disk_cache::CacheCategory::ALL {
                            if ui
                                .button(category.label())
                                .on_hover_text(category.description())
                                .clicked()
                            {
                                disk_cache::request_clear(Some(category));
                                ui.close();
                            }
                        }
                    }).response.on_hover_text("Choose which downloaded data to remove. You may have to download it again.");
                    if cache_busy {
                        ui.spinner();
                    }
                });
                if let Some(report) = disk_cache::last_report() {
                    ui.weak(report);
                }

                // Without a cap nothing is ever swept, and the cache grows for
                // as long as the application is used. One real cache reached
                // 42 GB this way while this window sat here looking healthy.
                if !budgets.any_limit() {
                    let size = cache_usage
                        .map(|usage| {
                            format!(
                                " It currently holds {}.",
                                disk_cache::format_bytes(
                                    usage.total_bytes() + usage.unclaimed.bytes
                                )
                            )
                        })
                        .unwrap_or_default();
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!(
                            "⚠ No limit is set, so nothing is ever deleted and this cache \
                             will grow without bound.{size}"
                        ),
                    )
                    .on_hover_text(
                        "Tick a limit above to have the least recently used files swept \
                         automatically.",
                    );
                }

                if budgets_changed {
                    if repairing_budgets {
                        self.cache_budget_state.repair_budgets = Some(budgets);
                    } else {
                        disk_cache::set_budgets(budgets);
                    }
                }
                if budgets_committed {
                    self.save_cache_budgets(budgets);
                    if !repairing_budgets {
                        disk_cache::request_eviction();
                    }
                }

                // Measuring walks the whole cache, so it always happens on
                // the maintenance thread; this only asks for a refresh when
                // the readout is missing or stale.
                let usage_age_secs = cache_usage.map(|usage| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        .saturating_sub(usage.measured_at_secs)
                });
                if !cache_busy && usage_age_secs.is_none_or(|age| age >= 30) {
                    disk_cache::request_scan();
                }
                if cache_busy {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(500));
                }

                }));
            if !is_open {
                self.layers.show_terrain_settings_window = false;
            }
        }
    }
}
