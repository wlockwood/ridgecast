//! Secondary application windows and editors.
//!
//! Long-running operations initiated here report through application-owned
//! channels rather than blocking egui's frame loop.

mod about;
mod antenna_controls;
mod application_preferences;
mod bulk_node_editor;
mod cache_budget_warning;
mod clipboard;
mod coverage_cache_warning;
mod delete_nodes_confirm;
mod document_transition;
mod download_row;
mod downloads;
mod error_dialog;
mod evaluated_link;
mod gedtm_settings;
mod gis_export;
mod import_groups;
mod importing_nodes;
mod land_cover_settings;
mod network_merge_report;
mod network_migration_warning;
pub(crate) mod node_attributes;
mod node_editor;
mod node_editor_guide;
mod node_groups;
mod node_groups_manager;
mod node_import_report;
mod node_menu;
mod node_sources;
mod offline_area;
mod point_data_check;
mod radio_mobile_import;
mod ruler_profile;
mod selected_link;
mod settings_save_error;
mod source_results;
mod startup_notices;
mod systems_manager;
mod terrain_settings;
mod visible_download_confirmations;

pub(crate) use antenna_controls::AzimuthTargetCache;
pub use bulk_node_editor::{BulkField, BulkGroupMode, BulkNodeEdit, BulkOverride};
pub(crate) use clipboard::{ClipboardTasks, clipboard_worker};
pub(crate) use import_groups::show_import_group_picker_ui;
pub(crate) use node_groups::EditorState as NodeGroupEditorState;
pub(crate) use node_menu::{
    NodeMenuAccess, NodeMenuRequest, PUBLISHER_ONLY_CATALOG, VIEW_ONLY_NETWORK,
    node_context_menu_delete_item, node_context_menu_edit_items, node_context_menu_header,
    node_context_menu_independent_paths_item, node_context_menu_items,
};
pub(crate) use point_data_check::PointDataCheck;
pub(crate) use source_results::SourceResults;

use crate::app::RidgeCastApp;
use eframe::egui;

pub(crate) const TILT_TOOLTIP: &str = "\
Where the main lobe points in elevation: positive tilts the beam above the \
horizon, negative below it.
The link profile window shows the resulting beam against each path, but tilt is \
charged against RF gain only when an optional vertical taper or measured elevation cut is enabled.";

pub(crate) const DIRECTIONAL_TOOLTIP: &str = "\
Omnidirectional antennas radiate their full gain at every bearing.
A directional antenna reaches its rated gain only along its azimuth and \
falls off toward the back by the front-to-back ratio.";

pub(crate) const AZIMUTH_TOOLTIP: &str = "\
Compass heading the main lobe points, in degrees true: 0 = North, 90 = East, \
180 = South, 270 = West.
Use \"Select target…\" to lock the antenna onto another unit; the heading is \
then recomputed whenever either unit moves, and this box is read-only until \
the lock is cleared.";

pub(crate) const FRONT_TO_BACK_TOOLTIP: &str = "\
How much weaker the antenna is directly behind the boresight than in front of \
it. Larger values mean a more sharply focused antenna.
Rules of thumb: 0 dB behaves like an omni, 10-15 dB for a corner reflector or \
panel, ~20 dB for a typical Yagi, 30 dB or more for a dish.
Gain is tapered smoothly between the front and the back, so a signal off the \
side of the antenna loses half of this value.";

/// Placeholder shown in place of a value the selected nodes disagree on.
pub(crate) const MIXED_VALUE_HINT: &str = "(mixed)";

/// Label for one node-menu action.
///
/// Because the node context menu header already names the target node (or the
/// selected count), single-node items stay concise ("Edit…", "Delete") and
/// multi-node selections show the counted plural ("Edit 2 Nodes…", "Delete 7 Nodes").
pub(crate) fn node_action_label(verb: &str, count: usize, ellipsis: bool) -> String {
    let suffix = if ellipsis { "…" } else { "" };
    if count > 1 {
        format!("{verb} {count} Nodes{suffix}")
    } else {
        format!("{verb}{suffix}")
    }
}

impl RidgeCastApp {
    /// Returns the terrain-download estimate for the Site Finder's current bounds, or `None`
    /// while one is being computed.
    ///
    /// The estimate runs on a worker; results are keyed by a fingerprint of the bounds, the
    /// terrain-source settings and the terrain data version, so any change invalidates them.
    /// The generation counter lets a superseded worker notice it is stale and stop.
    pub(crate) fn poll_site_finder_terrain_estimate(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<crate::engine::terrain::TerrainRequestEstimate> {
        use std::hash::{Hash, Hasher};

        let bounds = self
            .site_scan
            .site_workbench
            .locked_bounds
            .or(self.visible_bounds)
            .map(|bounds| {
                if self.site_settings.objective
                    == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints
                {
                    let targets: Vec<(f64, f64)> = self
                        .resolve_site_targets()
                        .into_iter()
                        .map(|target| (target.lat, target.lon))
                        .collect();
                    let noise_pad = if self.site_settings.factor_in_ambient_noise {
                        self.mesh
                            .config
                            .ambient_noise
                            .context_radius_m
                            .max(self.mesh.config.ambient_noise.local_radius_m)
                    } else {
                        0.0
                    };
                    crate::engine::site_finder::required_terrain_bounds_for_targets(
                        bounds,
                        None,
                        &targets,
                        self.site_scan.resolution_m.max(1000.0) + noise_pad,
                    )
                } else {
                    crate::engine::site_finder::required_terrain_bounds(
                        bounds,
                        None,
                        self.coverage_settings.range_m,
                    )
                }
            })?;
        let config = self.terrain_manager.config();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for value in [bounds.west, bounds.south, bounds.east, bounds.north] {
            value.to_bits().hash(&mut hasher);
        }
        config.enable_3dep.hash(&mut hasher);
        config.enable_3dep_s3_mirror.hash(&mut hasher);
        config.enable_gedtm30.hash(&mut hasher);
        config.gedtm30_vertical_offset_m.to_bits().hash(&mut hasher);
        config.enable_glo30.hash(&mut hasher);
        config.enable_legacy_skadi_fallback.hash(&mut hasher);
        config
            .three_dep_target_resolution_m
            .to_bits()
            .hash(&mut hasher);
        self.terrain_manager
            .terrain_data_version()
            .hash(&mut hasher);
        let fingerprint = hasher.finish();

        let mut received = None;
        let mut disconnected = false;
        if let Some((_, rx)) = &self.site_scan.terrain_estimate_rx {
            match rx.try_recv() {
                Ok(result) => received = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => disconnected = true,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((result_fingerprint, estimate)) = received {
            self.site_scan.terrain_estimate = Some((result_fingerprint, estimate));
            self.site_scan.terrain_estimate_rx = None;
        } else if disconnected {
            self.site_scan.terrain_estimate_rx = None;
        }

        if self
            .site_scan
            .terrain_estimate
            .as_ref()
            .is_some_and(|(estimate_fingerprint, _)| *estimate_fingerprint == fingerprint)
        {
            return self
                .site_scan
                .terrain_estimate
                .as_ref()
                .map(|(_, estimate)| estimate.clone());
        }

        let request_is_current = self
            .site_scan
            .terrain_estimate_rx
            .as_ref()
            .is_some_and(|(request_fingerprint, _)| *request_fingerprint == fingerprint);
        if !request_is_current {
            self.site_scan.terrain_estimate_version =
                self.site_scan.terrain_estimate_version.wrapping_add(1);
            let version = self.site_scan.terrain_estimate_version;
            self.site_scan
                .terrain_estimate_generation
                .store(version, std::sync::atomic::Ordering::Release);
            let terrain = self.terrain_manager.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.site_scan.terrain_estimate_rx = Some((fingerprint, rx));
            let ctx = ctx.clone();
            let generation = self.site_scan.terrain_estimate_generation.clone();
            std::thread::spawn(move || {
                if let Some(estimate) =
                    terrain.estimate_site_finder_terrain_cancellable(bounds, &generation, version)
                    && generation.load(std::sync::atomic::Ordering::Acquire) == version
                {
                    let _ = tx.send((fingerprint, estimate));
                    ctx.request_repaint();
                }
            });
        }
        None
    }

    /// Switches the app onto a cache layout that a worker already prepared on disk: cancels
    /// in-flight downloads, swaps in the prepared terrain, land-cover and population
    /// managers, rebuilds the map and coverage caches, and starts a coverage refresh.
    pub(crate) fn apply_cache_layout(
        &mut self,
        ctx: &egui::Context,
        prepared: crate::app::PreparedCacheLayout,
    ) {
        crate::engine::download_tracker::cancel_all();
        let cache_layout = prepared.layout;
        cache_layout.activate_with_budgets(crate::engine::disk_cache::budgets());

        let old_memory = self.map_manager.memory.clone();
        let base_map = self.map_manager.base_map;
        self.map_manager = crate::map::tiles::MapManager::new_prepared(
            ctx.clone(),
            Some(cache_layout.map_tiles.clone()),
            base_map,
        );
        self.map_manager.memory = old_memory;
        self.map_3d.rebind_cache(cache_layout.map_tiles.clone());

        // Preferences may have changed while the worker prepared the cache.
        prepared
            .terrain_manager
            .update_config(self.terrain_manager.config());
        self.terrain_manager = prepared.terrain_manager;
        self.terrain_manager.activate_runtime_config();
        self.water_vector = std::sync::Arc::new(crate::map::water_vector::WaterVectorService::new(
            cache_layout.root.clone(),
            crate::app::repaint_wake(ctx),
        ));
        self.map_manager.srtm_tiles = Some(
            crate::map::srtm::SrtmTiles::new(self.terrain_manager.clone(), ctx.clone())
                .with_land_cover(prepared.land_cover_manager.clone())
                .with_water(self.water_vector.clone()),
        );

        let land_cover_manager = prepared.land_cover_manager;
        land_cover_manager.preload_cached_tiles();
        self.land_cover_manager = land_cover_manager.clone();
        self.map_manager.land_cover_tiles = Some(crate::map::landcover::LandCoverTiles::new(
            land_cover_manager,
            ctx.clone(),
        ));

        prepared
            .population_manager
            .update_sources(self.population_manager.sources());
        self.population_manager = prepared.population_manager;
        self.population_manager.preload_cached_tiles();

        self.amateur.rebind_cache(&cache_layout.root);
        self.amateur.start_bundled_import_if_needed(ctx);
        self.coverage_display.cache_mgr = std::sync::Arc::new(std::sync::Mutex::new(
            crate::engine::coverage_cache::CoverageCache::new(&cache_layout.root),
        ));
        self.active_cache_root = cache_layout.root;
        self.invalidate_link_profile_sources();
        self.trigger_coverage_for_selection(ctx, false);
    }
}
