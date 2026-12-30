//! LiDAR acquisition and surface controls in Terrain & Geodata Settings.
use crate::app::RidgeCastApp;
use crate::engine::propagation::{PropagationModel, PropagationSettings};
use eframe::egui;

mod source_catalog;

fn modeled_clutter_checkbox(
    ui: &mut egui::Ui,
    enabled: &mut bool,
    terrain: &crate::engine::terrain::TerrainManagerConfig,
) -> egui::Response {
    // A saved option stays visible and can be turned off if a source is disabled.
    let can_change = *enabled || (terrain.enable_gedtm30 && terrain.enable_glo30);
    ui.add_enabled(
        can_change,
        egui::Checkbox::new(enabled, "Estimate missing clutter from global terrain models"),
    )
    .on_hover_text("Estimate coarse obstruction heights from GLO-30 and GEDTM30 where GEDTM30 supplies ground and measured heights are unavailable. Different survey dates and height errors can produce false or missing obstructions. Where GLO-30 supplies the elevation profile, RidgeCast avoids adding separate clutter heights because the profile already includes the surface. This option bypasses saved link and coverage results.")
    .on_disabled_hover_text("Enable the two terrain data sources listed below to use this estimate.")
}

impl RidgeCastApp {
    /// Source browsing uses an immutable snapshot; initialization/reload stays on workers.
    fn lidar_sources_ui(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::engine::lidar::sources;
        let repaint = ui.ctx().clone();
        sources::initialize_async(move || repaint.request_repaint());
        let snapshot = sources::snapshot();
        if snapshot.catalog.sources.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading LiDAR source catalog…");
            });
            if let Some(warning) = &snapshot.warning {
                ui.colored_label(egui::Color32::YELLOW, warning);
            }
            return false;
        }
        let actions = source_catalog::show(
            ui,
            &mut self.radio_settings.propagation_settings.itm_dsm,
            &snapshot,
        );
        if actions.reload {
            let repaint = ui.ctx().clone();
            sources::reload_async(move || repaint.request_repaint());
        }
        if actions.import_local {
            self.local_data.open = true;
        }
        actions.changed
    }

    /// Draw source and extraction controls without performing acquisition on the UI thread.
    pub(super) fn lidar_settings_ui(
        &mut self,
        ui: &mut egui::Ui,
        terrain: &crate::engine::terrain::TerrainManagerConfig,
    ) -> bool {
        let mut propagation_changed = false;
        let applicable =
            self.radio_settings.propagation_settings.model == PropagationModel::ItmLongleyRice;
        if !applicable {
            ui.small("These controls apply to ITM / Longley-Rice. Choose that model in Application Preferences.");
        }
        crate::app::ui::enabled_group(
            ui,
            applicable,
            "Choose ITM / Longley-Rice in Application Preferences to configure measured surfaces.",
            |ui| {
                ui.heading("LiDAR surface clutter");
                ui.group(|ui| {
                ui.label("Measured clutter above the configured terrain").on_hover_text(
                    "Use LiDAR to estimate heights of trees and buildings above the selected terrain. Where measured heights are missing, RidgeCast can use the enabled modeled fallback or its land-cover height assumptions.",
                );
                propagation_changed |= ui
                    .checkbox(
                        &mut self.radio_settings.propagation_settings.itm_dsm.land_cover_blobs,
                        "LiDAR inside each node's land-cover blob",
                    )
                    .on_hover_text(
                        "Prepare LiDAR around the connected patch of matching land cover under each node. The radius limits the search and the context margin expands the resulting area.",
                    )
                    .changed();
                propagation_changed |= ui
                    .checkbox(
                        &mut self.radio_settings.propagation_settings.itm_dsm.link_corridors,
                        "LiDAR along eligible node-to-node links",
                    )
                    .on_hover_text(
                        "Prepare LiDAR along links that pass an initial radio and terrain check. The link half-width sets how far to include on each side and beyond the ends.",
                    )
                    .changed();

                if self.radio_settings.propagation_settings.itm_dsm.enabled() {
                    egui::ComboBox::from_label("LiDAR ground policy")
                        .selected_text(self.radio_settings.propagation_settings.itm_dsm.ground_policy.label())
                        .show_ui(ui, |ui| {
                            for policy in crate::engine::propagation::GroundPolicy::ALL {
                                propagation_changed |= ui.selectable_value(
                                    &mut self.radio_settings.propagation_settings.itm_dsm.ground_policy,
                                    policy, policy.label(),
                                ).on_hover_text(policy.description()).changed();
                            }
                        }).response.on_hover_text(
                            "Choose how LiDAR estimates ground beneath obstructions. The legacy policy may mistake a roof for ground and predict too little obstruction.",
                        );
                    propagation_changed |= self.lidar_sources_ui(ui);
                    ui.small("Crops are reused from the managed disk cache").on_hover_text(
                        "Reuse saved LiDAR surfaces when they match the current area and settings.",
                    );
                    let resolution_setting = &mut self.radio_settings.propagation_settings.itm_dsm.dsm_resolution_m;
                    ui.horizontal_wrapped(|ui| {
                        for meters in [0.5, 1.0, 2.0, 5.0] {
                            let size = self.unit_system.height(meters);
                            if ui.add(egui::Button::selectable(*resolution_setting == meters, &size).frame_when_inactive(true))
                                .on_hover_text(format!("Use {size} LiDAR cells. Finer cells take more processing and storage."))
                                .clicked()
                            {
                                propagation_changed |= *resolution_setting != meters;
                                *resolution_setting = meters;
                            }
                        }
                    });
                    let response = crate::app::units::height_input(
                        ui,
                        self.unit_system,
                        resolution_setting,
                        0.5..=5.0,
                        "LiDAR cell size",
                        0.1,
                        "Set the spacing of the LiDAR grid. Halving it makes about four times as many cells to process and store.",
                    );
                    // Commit only when a drag ends or a typed value is accepted, so
                    // scrubbing does not trigger a recalculation per frame.
                    propagation_changed |= response.drag_stopped()
                        || response.lost_focus()
                        || (response.changed() && !response.dragged());
                    let resolution = self
                        .radio_settings.propagation_settings
                        .itm_dsm
                        .dsm_resolution_m
                        .max(0.5);
                    let margin = self
                        .radio_settings.propagation_settings
                        .itm_dsm
                        .surface_context_m;
                    let link_half_width = self
                        .radio_settings.propagation_settings
                        .itm_dsm
                        .link_half_width_m;
                    let blob_range = self
                        .radio_settings.propagation_settings
                        .itm_dsm
                        .blob_max_range_m;
                    // Rough uncompressed surface size in MiB for a width x height (m)
                    // area at the chosen cell size; display it beside the inputs.
                    let payload_mib = |width: f64, height: f64| {
                        crate::engine::lidar::plan::estimate_surface_bytes(
                            &[(0.0, width, 0.0, height)], resolution,
                        ) as f64 / (1024.0 * 1024.0)
                    };
                    let link_mib_per_km = payload_mib(1_000.0 + 2.0 * link_half_width, 2.0 * link_half_width);
                    let node_min_mib = payload_mib(2.0 * margin, 2.0 * margin);
                    let node_max_mib = payload_mib(2.0 * (blob_range + margin), 2.0 * (blob_range + margin));
                    if self.radio_settings.propagation_settings.itm_dsm.land_cover_blobs {
                        let response = crate::app::units::height_input(
                            ui,
                            self.unit_system,
                            &mut self.radio_settings.propagation_settings.itm_dsm.surface_context_m,
                            25.0..=500.0,
                            "Node surface context margin",
                            1.0,
                            "Set how far the prepared LiDAR extends beyond the node's land-cover patch. More context takes more processing and storage.",
                        );
                        propagation_changed |= response.drag_stopped()
                            || response.lost_focus()
                            || (response.changed() && !response.dragged());
                        let response = crate::app::units::height_input(
                            ui,
                            self.unit_system,
                            &mut self.radio_settings.propagation_settings.itm_dsm.blob_max_range_m,
                            30.0..=1_000.0,
                            "Blob maximum radius",
                            1.0,
                            "Limit how far to search around each node for connected land of the same type. The context margin expands the area after that search.",
                        );
                        propagation_changed |= response.drag_stopped()
                            || response.lost_focus()
                            || (response.changed() && !response.dragged());
                    }
                    if self.radio_settings.propagation_settings.itm_dsm.link_corridors {
                        let response = crate::app::units::height_input(
                            ui,
                            self.unit_system,
                            &mut self.radio_settings.propagation_settings.itm_dsm.link_half_width_m,
                            1.0..=25.0,
                            "Link half-width",
                            1.0,
                            "Distance on each side of the direct node-to-node line and beyond each terminal. Three meters (10 ft) defines a roughly six-meter (20 ft) path. Wider values grow storage and LiDAR processing approximately linearly and are useful when coordinate uncertainty is larger. Node surface context does not affect this area.",
                        );
                        propagation_changed |= response.drag_stopped()
                            || response.lost_focus()
                            || (response.changed() && !response.dragged());
                    }
                    ui.small(match (
                        self.radio_settings.propagation_settings.itm_dsm.land_cover_blobs,
                        self.radio_settings.propagation_settings.itm_dsm.link_corridors,
                    ) {
                        (true, true) => format!(
                            "Estimated surface payload per acquisition: node {:.1}–{:.1} MiB each · link {}",
                            node_min_mib, node_max_mib, self.unit_system.storage_per_distance(link_mib_per_km),
                        ),
                        (true, false) => format!(
                            "Estimated surface payload per acquisition: node {:.1}–{:.1} MiB each",
                            node_min_mib, node_max_mib,
                        ),
                        (false, true) => format!(
                            "Estimated surface payload per acquisition: link {}",
                            self.unit_system.storage_per_distance(link_mib_per_km),
                        ),
                        (false, false) => String::new(),
                    })
                    .on_hover_text(
                        "Estimated size of the processed surface before compression for one LiDAR acquisition. Download size and actual disk use may differ.",
                    );
                    let status = crate::engine::itm_dsm::cache_status();
                    let evidence = &status.support_summary;
                    ui.small(format!(
                        "Stored support: {} / {} cells usable conservatively; {} with legacy policy",
                        evidence.conservative_usable_cells, evidence.cells, evidence.legacy_usable_cells,
                    )).on_hover_text(
                        "Count saved LiDAR cells each ground policy can use. Overlapping areas can count more than once.",
                    );
                    ui.label(format!(
                        "Cache: {} persistent · {} decoded · {} new this session",
                        status.indexed_surfaces,
                        status.decoded_surfaces,
                        status.builds,
                    ))
                    .on_hover_text(format!(
                        "Decoded memory: {:.1} of {:.0} MiB\nStored origins: {} blob · {} link · {} legacy/unclassified\nAttributed disk: {:.1} MiB blob · {:.1} MiB link · {:.1} MiB context · {:.1} MiB unclassified\nMemory hits: {} · disk hits: {} · covering-area reuses: {} · failures: {}\nLast activity: {}\n\nDisk attribution is proportional to the tagged core/context raster area; compressed bytes cannot be divided exactly within one GeoTIFF. The map's Cached LiDAR hillshade control appears under Land Cover visibility while either LiDAR mode is enabled.",
                        status.decoded_bytes as f64 / (1024.0 * 1024.0),
                        status.decoded_limit_bytes as f64 / (1024.0 * 1024.0),
                        status.blob_surfaces,
                        status.link_surfaces,
                        status.unclassified_surfaces,
                        status.disk_blob_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_link_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_context_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_unclassified_bytes as f64 / (1024.0 * 1024.0),
                        status.memory_hits,
                        status.disk_hits,
                        status.coverage_reuses,
                        status.failures,
                        status.last_event,
                    ));
                    ui.small(format!(
                        "Stored: {:.1} MiB blob · {:.1} MiB context · {:.1} MiB link",
                        status.disk_blob_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_context_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_link_bytes as f64 / (1024.0 * 1024.0),
                    ))
                    .on_hover_text(
                        "Actual cache-directory bytes apportioned by each manifest's measured core and context areas. Legacy surfaces without tags are omitted from this line and reported in the cache tooltip.",
                    );
                    if !status.last_event.is_empty() {
                        ui.small(format!("Latest LiDAR activity: {}", status.last_event))
                            .on_hover_text("The latest acquisition, fallback, build or reuse event across LiDAR jobs. This is not a map of which provider supplied each location.");
                    }
                }
            });
                ui.heading("Modeled clutter fallback");
                ui.group(|ui| {
                let enabled = &mut self.radio_settings.propagation_settings.itm_dsm.coarse_global_obstruction;
                propagation_changed |= modeled_clutter_checkbox(ui, enabled, terrain).changed();
                match (terrain.enable_gedtm30, terrain.enable_glo30) {
                    (false, false) => ui.small("Enable GEDTM30 modeled ground and Copernicus GLO-30 under Terrain Data Sources above."),
                    (false, true) => ui.small("Enable GEDTM30 modeled ground under Terrain Data Sources above."),
                    (true, false) => ui.small("Enable Copernicus GLO-30 under Terrain Data Sources above."),
                    (true, true) => ui.small("Applies where GEDTM30 supplies ground and a GLO-30 surface is available."),
                };
                if *enabled && !self.land_cover_config.enabled {
                    ui.small("Enable Land Cover in Propagation in Land Cover Settings to include class-based signal loss. Estimated heights can still affect surface-mounted antennas.");
                }
            });
            },
        );
        propagation_changed
    }

    /// Use the same save, invalidation and recalculation behavior from either settings window.
    pub(super) fn commit_propagation_settings(
        &mut self,
        ctx: &egui::Context,
        previous_propagation: &PropagationSettings,
    ) {
        self.radio_settings.propagation_settings = self
            .radio_settings
            .propagation_settings
            .clone()
            .normalized();
        crate::engine::propagation::configure(self.radio_settings.propagation_settings.clone());
        self.save_propagation_settings();
        self.link_inspection.preview_link_eval = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.evaluate_link = None;
        if previous_propagation.model != self.radio_settings.propagation_settings.model
            || previous_propagation.itm != self.radio_settings.propagation_settings.itm
            || previous_propagation.p1812_time_percent
                != self.radio_settings.propagation_settings.p1812_time_percent
            || (self.radio_settings.propagation_settings.model
                == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                && previous_propagation.p1812_complete
                    != self.radio_settings.propagation_settings.p1812_complete)
            || previous_propagation.itm_dsm != self.radio_settings.propagation_settings.itm_dsm
        {
            self.invalidate_link_profile_sources();
            self.refresh_propagation_results(ctx);
        }
    }
}

fn mirror_list_ui(
    ui: &mut egui::Ui,
    mirrors: &mut Vec<crate::engine::geodata_sources::MirrorEndpoint>,
) -> (bool, bool) {
    let mut changed = false;
    let mut committed = false;
    let mut move_item = None;
    let mut remove = None;
    let count = mirrors.len();
    for (index, mirror) in mirrors.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.horizontal(|ui| {
                if ui.add_enabled(index > 0, egui::Button::new("↑")).on_disabled_hover_text("This mirror is already first.").on_hover_text("Move this mirror earlier for equal-load selection and fallback.").clicked() { move_item = Some((index, index - 1)); }
                if ui.add_enabled(index + 1 < count, egui::Button::new("↓")).on_disabled_hover_text("This mirror is already last.").on_hover_text("Move this mirror later for equal-load selection and fallback.").clicked() { move_item = Some((index, index + 1)); }
                if ui.button("×").on_hover_text("Remove this mirror from the selected source's override list.").clicked() { remove = Some(index); }
                let toggled = ui.checkbox(&mut mirror.enabled, "").on_hover_text("Include this equivalent endpoint in balancing and failover.").changed();
                changed |= toggled;
                committed |= toggled;
                let label = ui.text_edit_singleline(&mut mirror.label).on_hover_text("Name that tells this mirror apart from the others in the list. The URL template below, not this name, decides which server is contacted.");
                changed |= label.changed();
                committed |= label.lost_focus();
            });
            let url = ui.text_edit_singleline(&mut mirror.url_template)
                .on_hover_text("HTTPS template: catalog sources use {url} for the canonical URL and {path} for its object path. Native USGS uses {dataset}/{path}; native NOAA uses bucket-relative {path}. Mirrors must serve the same object.");
            changed |= url.changed();
            committed |= url.lost_focus();
        });
    }
    if let Some((from, to)) = move_item {
        mirrors.swap(from, to);
        changed = true;
        committed = true;
    }
    if let Some(index) = remove {
        mirrors.remove(index);
        changed = true;
        committed = true;
    }
    if ui
        .add_enabled(mirrors.len() < 16, egui::Button::new("Add mirror"))
        .on_disabled_hover_text("Remove a mirror before adding another. The list holds 16.")
        .on_hover_text("Add an endpoint for the same provider dataset, up to 16 entries.")
        .clicked()
    {
        mirrors.push(crate::engine::geodata_sources::MirrorEndpoint::new(
            "Mirror",
            "https://example.invalid/{path}",
        ));
        changed = true;
    }
    (changed, committed || (changed && mirrors.len() != count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use crate::engine::terrain::TerrainManagerConfig;

    #[test]
    fn modeled_fallback_requires_both_sources_and_can_always_be_turned_off() {
        let ctx = egui::Context::default();
        let frame = |selected: &mut bool, terrain: &TerrainManagerConfig, events| {
            let mut control = None;
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    control = Some(modeled_clutter_checkbox(ui, selected, terrain));
                },
            );
            control.unwrap()
        };
        let click = |selected: &mut bool, terrain: &TerrainManagerConfig| {
            let point = frame(selected, terrain, vec![]).rect.center();
            for pressed in [true, false] {
                frame(
                    selected,
                    terrain,
                    vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        let mut selected = false;
        let mut terrain = TerrainManagerConfig {
            enable_gedtm30: false,
            enable_glo30: true,
            ..Default::default()
        };
        assert!(!frame(&mut selected, &terrain, vec![]).enabled());
        click(&mut selected, &terrain);
        assert!(!selected);
        terrain.enable_gedtm30 = true;
        click(&mut selected, &terrain);
        assert!(selected);
        terrain.enable_glo30 = false;
        click(&mut selected, &terrain);
        assert!(!selected);
        assert!(!frame(&mut selected, &terrain, vec![]).enabled());
    }
}
