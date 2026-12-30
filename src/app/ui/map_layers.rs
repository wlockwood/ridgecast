//! Shared Layers content for floating and pinned map drawers.
use crate::app::RidgeCastApp;
use eframe::egui;

impl RidgeCastApp {
    /// Draws the Layers drawer: base map, coverage styling, amateur, vector, terrain, land-cover
    /// and DSM overlays, and data-preparation tools. Runs on the UI thread every frame it is
    /// visible; settings are persisted only when an edit finishes (drag release or discrete
    /// change), not on every slider frame.
    pub(crate) fn show_map_layers(&mut self, ui: &mut egui::Ui) {
        let flat_map = !self.map_3d.active();
        let advanced_layers = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
        if flat_map
            && advanced_layers
            && self
                .surface_level(crate::app::UiSurface::MapViewport)
                .is_basic()
        {
            ui.weak("The map uses Basic. Amateur licenses, land cover, LiDAR, and vector layers apply when the map is set to Advanced.");
        }
        let previous_base_map = self.map_manager.base_map;
        egui::ComboBox::from_label("Base Map")
                    .selected_text(self.map_manager.base_map.label())
                    .show_ui(ui, |ui| {
                        for base_map in crate::map::tiles::BaseMap::ALL {
                            ui.selectable_value(
                                &mut self.map_manager.base_map,
                                base_map,
                                base_map.label(),
                            ).on_hover_text(format!("Use {} as the map background.", base_map.label()));
                        }
                    })
                    .response
                    .on_hover_text(
                        "None uses a plain white background, Road uses OpenStreetMap, Topographic uses OpenTopoMap, and Satellite / Aerial uses Esri World Imagery.",
                    );
        if self.map_manager.base_map != previous_base_map {
            self.save_map_settings();
            ui.ctx().request_repaint();
        }

        ui.separator();

        egui::CollapsingHeader::new("Coverage appearance").id_salt("coverage_appearance").default_open(true).show(ui, |ui| {
                // --- Visual Settings ---
                ui.separator();
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let mut visual_changed = false;

                // Visual processing restarts a background job over the whole cached result, so it
                // is triggered when a drag ends rather than every frame.
                if advanced {
                    let blur_slider = ui.add(
                        crate::app::ui::slider(&mut self.coverage_settings.blur_radius, 0..=20).text("Blur Radius (Heatmap)")
                    ).on_hover_text("Averages fade margins over visible coverage hexes within this many hex steps. Ownership and Redundancy blend their category colors instead. Hidden hexes stay hidden. Set to 0 to show each hex's own prediction. Does not change coverage statistics.");
                    if blur_slider.drag_stopped() || (blur_slider.changed() && !blur_slider.dragged()) {
                        visual_changed = true;
                    }

                    let cluster_slider = ui.add(
                        crate::app::ui::slider(&mut self.coverage_settings.min_cluster_size, 1..=20).text("Min Cluster Size")
                    ).on_hover_text("Hides groups with fewer than this many edge-connected visible coverage hexes before applying blur. Set to 1 to keep all visible groups. Adjacency uses the calculated grid. Does not change coverage statistics.");
                    if cluster_slider.drag_stopped() || (cluster_slider.changed() && !cluster_slider.dragged()) {
                        visual_changed = true;
                    }
                }

                if ui.checkbox(&mut self.coverage_settings.use_patterns, "Use Patterns (Colorblind)").on_hover_text("Draws characters inside hexes to represent signal strength for better colorblind accessibility.").changed() {
                    visual_changed = true;
                }

                if visual_changed {
                    self.trigger_visual_processing(ui.ctx());
                }

                let mut map_settings_changed = false;
                if advanced {
                    let previous_blend_mode = self.coverage_settings.blend_mode;
                    ui.horizontal(|ui| {
                        ui.label("Blend")
                            .on_hover_text("How this overlay is combined with the base map.");
                        egui::ComboBox::from_id_salt("coverage_blend")
                            .selected_text(self.coverage_settings.blend_mode.label())
                            .width(90.0)
                            .show_ui(ui, |ui| {
                                for mode in crate::map::tiles::OverlayBlendMode::ALL {
                                    ui.selectable_value(&mut self.coverage_settings.blend_mode, mode, mode.label())
                                        .on_hover_text(match mode {
                                            crate::map::tiles::OverlayBlendMode::Normal => {
                                                "Alpha-composite this overlay above the base map."
                                            }
                                            crate::map::tiles::OverlayBlendMode::Multiply => {
                                                "Multiply the overlay with the base map to preserve roads, labels, and terrain detail."
                                            }
                                        });
                                }
                            }).response.on_hover_text("Choose how coverage colors combine with the base map.");
                    });
                    map_settings_changed |= self.coverage_settings.blend_mode != previous_blend_mode;
                }

                // The slider edits a whole-percent copy; the stored opacity is a 0..=1 fraction.
                let mut opacity_pct = (self.coverage_settings.opacity * 100.0).round() as u32;
                let opacity_response = ui.add(
                    crate::app::ui::slider(&mut opacity_pct, 0..=100)
                        .suffix("%")
                        .text("Opacity"),
                );
                let opacity_response = opacity_response.on_hover_text(if advanced {
                    "At 100%, coverage fills are opaque in Normal and tint the basemap at full strength in Multiply. Packet probability and missing terrain use relative transparency. At 0%, coverage is hidden."
                } else {
                    "Adjust how strongly coverage colors show over the map. At 0%, the coverage layer disappears."
                });
                if opacity_response.changed() {
                    self.coverage_settings.opacity = opacity_pct as f32 / 100.0;
                }
                map_settings_changed |= opacity_response.drag_stopped()
                    || (opacity_response.changed() && !opacity_response.dragged());

                if map_settings_changed {
                    self.save_map_settings();
                }

                }).header_response.on_hover_text("Coverage styling changes the map appearance without changing the calculated prediction or statistics.");
        if flat_map && advanced_layers {
            // Amateur Licenses
            let mut amateur_visibility_changed = false;
            ui.horizontal(|ui| {
                    amateur_visibility_changed |= ui
                        .checkbox(
                            &mut self.amateur.show_overlay,
                            "Amateur licenses",
                        )
                        .on_hover_text(
                            "Plot FCC amateur-license mailing addresses. RidgeCast downloads the catalog if needed. Addresses may differ from where radios are installed.",
                        )
                        .changed();
                    if self.amateur.is_loading_overlay() {
                        ui.add(egui::Spinner::new().size(14.0))
                            .on_hover_text(self.amateur.overlay_loading_message());
                    } else if self.amateur.is_viewport_too_broad() {
                        ui.colored_label(egui::Color32::from_rgb(225, 170, 70), "⚠")
                            .on_hover_text(
                                "Zoom in to display amateur licenses; this view is too broad.",
                            );
                    }
                });

            if amateur_visibility_changed {
                self.amateur.overlay_visibility_changed();
                self.save_map_settings();
                ui.ctx().request_repaint();
            }

            if self.amateur.show_overlay {
                if matches!(
                    self.amateur.operation,
                    Some("FCC refresh" | "FCC import" | "Geocoding")
                ) {
                    ui.small(&self.amateur.operation_message);
                } else if let Some(guidance) = self.amateur.catalog_guidance() {
                    ui.small(guidance)
                        .on_hover_text(self.amateur.last_error.as_deref().unwrap_or(guidance));
                }
            }

            if self.amateur.show_overlay {
                egui::CollapsingHeader::new("Amateur Options")
                        .id_salt("amateur_options")
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .button("Config")
                                            .on_hover_text(
                                                "Open amateur-license filters, data freshness, FCC refresh, and nearby geocoding settings.",
                                            )
                                            .clicked()
                                        {
                                            self.amateur.show_window = true;
                                        }
                                    },
                                );
                            });

                            let previous_ham_color_mode = self.amateur.color_mode;
                            egui::ComboBox::from_label("Ham colors")
                                .selected_text(self.amateur.color_mode.label())
                                .show_ui(ui, |ui| {
                                    for mode in crate::app::amateur_ui::HamColorMode::ALL {
                                        ui.selectable_value(
                                            &mut self.amateur.color_mode,
                                            mode,
                                            mode.label(),
                                        )
                                        .on_hover_text(match mode {
                                            crate::app::amateur_ui::HamColorMode::LicenseClass => {
                                                "Color individual licenses by FCC operator class; grouped markers use a neutral cluster color."
                                            }
                                            crate::app::amateur_ui::HamColorMode::SiteFinderScore => {
                                                "Color licenses from red to green using the Site Finder cells currently loaded at their locations."
                                            }
                                            crate::app::amateur_ui::HamColorMode::LinkCount => {
                                                "Color markers by how many candidate links they have to other amateur-license locations."
                                            }
                                        });
                                    }
                                })
                                .response
                                .on_hover_text(
                                    "Color amateur-license markers by license class, Site Finder score, or candidate link count.",
                                );

                            let callsigns_changed = ui
                                .checkbox(&mut self.amateur.show_callsigns, "Show callsigns")
                                .on_hover_text(
                                    "Draw callsigns beside individual licenses. Grouped markers show one callsign plus the additional-license count.",
                                )
                                .changed();

                            if self.amateur.color_mode != previous_ham_color_mode || callsigns_changed {
                                if callsigns_changed {
                                    self.amateur.filters_changed();
                                }
                                self.save_map_settings();
                                ui.ctx().request_repaint();
                            }

                            match self.amateur.color_mode {
                                crate::app::amateur_ui::HamColorMode::LicenseClass => {
                                    ui.small("Class colors: Technician blue · General green · Extra purple.")
                                        .on_hover_text(
                                            "Advanced is orange, Novice is gray, Technician Plus is cyan, and grouped or unknown licenses use a neutral cluster color.",
                                        );
                                }
                                crate::app::amateur_ui::HamColorMode::SiteFinderScore => {
                                    ui.small("Site score colors: lower red · higher green.")
                                        .on_hover_text(
                                            "Markers outside the currently loaded Site Finder results are gray.",
                                        );
                                }
                                crate::app::amateur_ui::HamColorMode::LinkCount => {
                                    ui.small("Link count colors: lone red · well-connected green.")
                                        .on_hover_text(
                                            "Markers are colored by the number of candidate links they have with other hams.",
                                        );
                                }
                            }

                            if !self.amateur.selected.is_empty() {
                                ui.small(format!(
                                    "{} amateur license{} selected at {} link location{}",
                                    self.amateur.selected.len(),
                                    if self.amateur.selected.len() == 1 { "" } else { "s" },
                                    self.amateur.selected_location_count(),
                                    if self.amateur.selected_location_count() == 1 {
                                        ""
                                    } else {
                                        "s"
                                    },
                                ))
                                .on_hover_text(
                                    "Co-located licenses count as one location when amateur links are evaluated.",
                                );
                            }

                            if self.amateur.selected_location_count() >= 2
                                && self.amateur.expected_analysis_seconds() > 2.0
                            {
                                ui.colored_label(
                                    egui::Color32::from_rgb(225, 170, 70),
                                    format!(
                                        "{} link locations selected; confirmation is required for the estimated {:.0}s calculation.",
                                        self.amateur.selected_location_count(),
                                        self.amateur.expected_analysis_seconds()
                                    ),
                                )
                                .on_hover_text(
                                    "Large amateur-link calculations wait for confirmation before starting.",
                                );
                            }
                        }).header_response.on_hover_text("License marker colors, callsign labels, catalog configuration, and selection details.");
            }

            // Vector Layers Section
            ui.separator();
            egui::CollapsingHeader::new("Vector Layers")
                    .id_salt("vector_layers_panel")
                    .default_open(true)
                    .show(ui, |ui| {
                        if ui.add_enabled(!self.vectors.import.busy(), egui::Button::new("Import Vector File(s)..."))
                            .on_hover_text("Import KML, KMZ, GeoJSON, or GPX on a cancellable worker.").on_disabled_hover_text("A layer import is already running; wait for it or cancel it below.")
                            .clicked()
                        {
                            self.import_vector_layers(ui.ctx(), None);
                        }
                        if self.vectors.import.busy() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                if ui.button("Cancel layer import").on_hover_text("Stop reading vector layers and keep the current document.").clicked() { self.vectors.import.cancel(); }
                            });
                        }
                        // Snapshot so `finish_vector_edit` can tell whether this frame changed anything;
                        // if so it records one undo command and saves the network.
                        let before_layers = self.vectors.overlays.clone();
                        let mut relink_layer = None;


                        if self.vectors.overlays.is_empty() {
                            ui.small("No custom vector layers loaded.");
                        } else {
                            let mut to_remove = None;
                            for (idx, layer) in self.vectors.overlays.iter_mut().enumerate() {
                                ui.push_id(format!("vec_layer_{idx}"), |ui| {
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut layer.enabled, &layer.name)
                                            .on_hover_text("Toggle visibility of this spatial vector layer on the map.");
                                        if ui.small_button("🗑").on_hover_text("Delete this vector layer").clicked() {
                                            to_remove = Some(idx);
                                        }
                                    });

                                    if let Some(error) = &layer.load_error { ui.colored_label(ui.visuals().error_fg_color, error); }
                                    if layer.routes_v1.is_none() && !layer.features.is_empty() {
                                        ui.colored_label(ui.visuals().warn_fg_color, "Older overlay. Reimport GPX tracks to restore original segment breaks.");
                                    }
                                    if ui.small_button("Relink source…").on_hover_text("Choose the source file for this layer, preserving its name, style, and visibility.").clicked() { relink_layer = Some(layer.id.clone()); }
                                    if layer.enabled {
                                        ui.indent("layer_details", |ui| {
                                            let mut stroke_color = egui::Color32::from_rgba_unmultiplied(
                                                layer.stroke_color[0], layer.stroke_color[1], layer.stroke_color[2], layer.stroke_color[3],
                                            );
                                            if ui.color_edit_button_srgba(&mut stroke_color).on_hover_text("Outline color").changed() {
                                                layer.stroke_color = [stroke_color.r(), stroke_color.g(), stroke_color.b(), stroke_color.a()];
                                            }
                                            let mut fill_color = egui::Color32::from_rgba_unmultiplied(layer.fill_color[0], layer.fill_color[1], layer.fill_color[2], layer.fill_color[3]);
                                            if ui.color_edit_button_srgba(&mut fill_color).on_hover_text("Polygon fill color and opacity.").changed() { layer.fill_color = [fill_color.r(), fill_color.g(), fill_color.b(), fill_color.a()]; }
                                            ui.add(crate::app::ui::slider(&mut layer.stroke_width, 0.5..=10.0).text("Stroke Width"))
                                                .on_hover_text("Line and polygon boundary stroke width in points.");

                                            let is_embedded = layer.storage_mode == crate::map::vector_layers::VectorStorageMode::Embedded;
                                            let mut mode_check = is_embedded;
                                            if ui.checkbox(&mut mode_check, "Embed in Project")
                                                .on_hover_text("When checked, layer geometries are saved inside the project file. When unchecked, external file path is referenced.")
                                                .changed() && let Err(error) = layer.set_embedded(mode_check)
                                            {
                                                layer.load_error = Some(error);
                                            }
                                        });
                                    }
                                });
                            }
                            if let Some(idx) = to_remove {
                                self.vectors.overlays.remove(idx);
                            }
                        }
                        self.finish_vector_edit(before_layers);
                        if let Some(id) = relink_layer { self.import_vector_layers(ui.ctx(), Some(id)); }
                    }).header_response.on_hover_text("Import vector overlays and manage visibility, source files, styles, or embedding.");
        }

        // Terrain Toggle
        if flat_map {
            ui.separator();

            let mut terrain_overlay_changed = false;
            if ui
                    .checkbox(&mut self.layers.show_srtm_options, "Terrain overlay")
                    .on_hover_text("Show elevation using Terrain & Geodata Settings and the appearance controls below. Oceans and lakes reveal the basemap; land below sea level remains visible.")
                    .changed()
                {
                    terrain_overlay_changed = true;
                }

            if self.layers.show_srtm_options {
                egui::CollapsingHeader::new("Terrain Options")
                        .id_salt("terrain_options")
                        .default_open(false)
                        .show(ui, |ui| {
                            if super::interface_level::shows(crate::app::InterfaceLevel::Advanced) {
                                let previous_blend_mode = self.layers.terrain_blend_mode;
                                ui.horizontal(|ui| {
                                    ui.label("Blend")
                                        .on_hover_text("How this overlay is combined with the base map.");
                                    egui::ComboBox::from_id_salt("terrain_blend")
                                        .selected_text(self.layers.terrain_blend_mode.label())
                                        .width(90.0)
                                        .show_ui(ui, |ui| {
                                            for mode in crate::map::tiles::OverlayBlendMode::ALL {
                                                ui.selectable_value(&mut self.layers.terrain_blend_mode, mode, mode.label())
                                                    .on_hover_text(match mode {
                                                        crate::map::tiles::OverlayBlendMode::Normal => {
                                                            "Alpha-composite this overlay above the base map."
                                                        }
                                                        crate::map::tiles::OverlayBlendMode::Multiply => {
                                                            "Multiply the overlay with the base map to preserve roads, labels, and terrain detail."
                                                        }
                                                    });
                                            }
                                        })
                                        .response
                                        .on_hover_text(
                                            "Choose how this overlay is combined with the base map: Normal alpha compositing or Multiply.",
                                        );
                                });
                                terrain_overlay_changed |= self.layers.terrain_blend_mode != previous_blend_mode;
                            }

                            let mut opacity_pct = (self.layers.terrain_opacity * 100.0).round() as u32;
                            let opacity_response = ui
                                .add(
                                    crate::app::ui::slider(&mut opacity_pct, 0..=100)
                                        .suffix("%")
                                        .text("Opacity"),
                                )
                                .on_hover_text(
                                    "Adjust how strongly this overlay appears without changing the underlying data.",
                                );
                            if opacity_response.changed() {
                                self.layers.terrain_opacity = opacity_pct as f32 / 100.0;
                            }
                            terrain_overlay_changed |= opacity_response.drag_stopped()
                                || (opacity_response.changed() && !opacity_response.dragged());

                            if super::interface_level::shows(crate::app::InterfaceLevel::Advanced) {
                                ui.separator();

                                ui.indent("srtm_settings", |ui| {
                                    let config = self.terrain_manager.config();
                                    let has_any_source = config.enable_3dep || config.enable_3dep_s3_mirror || config.enable_gedtm30 || config.enable_glo30 || config.enable_legacy_skadi_fallback;
                                    crate::app::ui::enabled_group(ui,has_any_source,"Enable an elevation source in Terrain Settings before choosing a relief style.", |ui| {
                                        egui::ComboBox::from_label("Draw Mode")
                                            .selected_text(match self.layers.srtm_options.draw_mode {
                                                crate::map::srtm::SrtmDrawMode::GrayScaledSlope => {
                                                    "Gray Scaled Slope"
                                                }
                                                crate::map::srtm::SrtmDrawMode::ColoredSlopeAbsolute => {
                                                    "Colored Slope (Absolute)"
                                                }
                                                crate::map::srtm::SrtmDrawMode::ColoredSlopeRelative => {
                                                    "Colored Slope (Relative)"
                                                }
                                                crate::map::srtm::SrtmDrawMode::XRay => "X-Ray",
                                                crate::map::srtm::SrtmDrawMode::XRayInverted => "X-Ray (Inverted)",
                                                crate::map::srtm::SrtmDrawMode::Rainbow => "Rainbow",
                                            })
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::GrayScaledSlope,
                                                    "Gray Scaled Slope",
                                                ).on_hover_text("Renders only slope shadows (hillshading) as a translucent grayscale layer, with no elevation colors. Useful for studying terrain roughness, ridges, and valleys without color clutter.");
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::ColoredSlopeAbsolute,
                                                    "Colored Slope (Absolute)",
                                                ).on_hover_text("Colors terrain by absolute elevation using the lower and upper elevation limits below, shaded by slope. Best for comparing absolute elevation values consistently across the entire map.");
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::ColoredSlopeRelative,
                                                    "Colored Slope (Relative)",
                                                ).on_hover_text("Colors terrain by relative elevation, automatically mapping the color gradient to the min/max elevations currently visible on screen. Best for magnifying local height differences in any terrain.");
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::XRay,
                                                    "X-Ray",
                                                ).on_hover_text("Renders elevation as raw grayscale values (higher is brighter), with no slope shading or shadows. Automatically scales to the visible viewport. Useful for seeing clear height contours.");
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::XRayInverted,
                                                    "X-Ray (Inverted)",
                                                ).on_hover_text("Renders inverted elevation as raw grayscale values (lower is brighter), with no slope shading or shadows. Automatically scales to the visible viewport. Useful for identifying low-lying areas or valleys.");
                                                ui.selectable_value(
                                                    &mut self.layers.srtm_options.draw_mode,
                                                    crate::map::srtm::SrtmDrawMode::Rainbow,
                                                    "Rainbow",
                                                ).on_hover_text("Colors terrain using a high-contrast rainbow spectrum mapped to elevation. Automatically scales to the visible viewport. Useful for spotting subtle elevation differences.");
                                            })
                                            .response
                                            .on_hover_text("Select how terrain elevation and shading are rendered on the map.");

                                        let show_elevation_sliders = self.layers.srtm_options.draw_mode == crate::map::srtm::SrtmDrawMode::ColoredSlopeAbsolute;
                                        let show_shading_sliders = matches!(
                                            self.layers.srtm_options.draw_mode,
                                            crate::map::srtm::SrtmDrawMode::GrayScaledSlope
                                                | crate::map::srtm::SrtmDrawMode::ColoredSlopeAbsolute
                                                | crate::map::srtm::SrtmDrawMode::ColoredSlopeRelative
                                        );

                                        if show_elevation_sliders {
                                            crate::app::units::height_input(
                                                ui,
                                                self.unit_system,
                                                &mut self.layers.srtm_options.bottom_elevation_m,
                                                -100.0..=1000.0,
                                                "Lower elevation",
                                                10.0,
                                                "Lowest elevation value to use for color mapping gradients. Elevations below this will be clamped.",
                                            );
                                            crate::app::units::height_input(
                                                ui,
                                                self.unit_system,
                                                &mut self.layers.srtm_options.top_elevation_m,
                                                100.0..=9000.0,
                                                "Upper elevation",
                                                100.0,
                                                "Highest elevation value to use for color mapping gradients. Elevations above this will be clamped.",
                                            );
                                        }

                                        if show_shading_sliders {
                                            ui.add(
                                                crate::app::ui::slider(&mut self.layers.srtm_options.contrast_pct, 0.0..=200.0).step_by(1.0)
                                                    .text("Contrast %"),
                                            ).on_hover_text("Adjusts the contrast of the terrain slope shading. High contrast makes hills look steeper.");
                                            ui.add(
                                                crate::app::ui::slider(&mut self.layers.srtm_options.brightness_pct, 0.0..=200.0).step_by(1.0)
                                                    .text("Brightness %"),
                                            ).on_hover_text("Adjusts the base brightness of the terrain layer.");
                                            ui.add(
                                                crate::app::ui::slider(&mut self.layers.srtm_options.light_azimuth_deg, 0.0..=360.0).step_by(1.0)
                                                .text("Light Azimuth (deg)"),
                                            ).on_hover_text("Direction of the light source for calculating terrain shadows (Hillshading). Usually 315 degrees (NW) looks most natural.");
                                        }
                                    });

                                    ui.collapsing("Contours", |ui| {
                                        ui.checkbox(&mut self.layers.srtm_options.contour_10m, "10m Contours")
                                            .on_hover_text("Draw contour lines at 10-meter elevation intervals.");
                                        ui.checkbox(&mut self.layers.srtm_options.contour_100m, "100m Contours")
                                            .on_hover_text("Draw contour lines at 100-meter elevation intervals.");
                                        ui.checkbox(&mut self.layers.srtm_options.contour_500m, "500m Contours")
                                            .on_hover_text("Draw contour lines at 500-meter elevation intervals.");
                                    }).header_response.on_hover_text(
                                        "Add elevation contour lines to the terrain visualization.",
                                    );
                                });
                            }
                        }).header_response.on_hover_text("Terrain appearance: blending, opacity, draw style, hillshade, and contours.");
            }

            if terrain_overlay_changed {
                self.save_map_settings();
                ui.ctx().request_repaint();
            }
        }

        if flat_map && advanced_layers {
            // Land Cover Toggle
            ui.separator();
            let mut land_cover_overlay_changed = false;
            if ui
                .checkbox(&mut self.layers.show_land_cover_overlay, "Land cover overlay")
                .on_hover_text(
                    "Show cached land-cover categories as a colored map overlay. Zoom in to reload downloaded crops after reopening the app. This changes map visibility only.",
                )
                .changed()
            {
                land_cover_overlay_changed = true;
            }

            if self.layers.show_land_cover_overlay {
                egui::CollapsingHeader::new("Land Cover Options")
                        .id_salt("land_cover_options")
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.small("Zoom in to load cached crops. In Advanced, use Layers → Data preparation → Download Visible Land Cover to fetch missing data.");
                            let previous_blend_mode = self.layers.land_cover_blend_mode;
                            ui.horizontal(|ui| {
                                ui.label("Blend")
                                    .on_hover_text("How this overlay is combined with the base map.");
                                egui::ComboBox::from_id_salt("land_cover_blend")
                                    .selected_text(self.layers.land_cover_blend_mode.label())
                                    .width(90.0)
                                    .show_ui(ui, |ui| {
                                        for mode in crate::map::tiles::OverlayBlendMode::ALL {
                                            ui.selectable_value(&mut self.layers.land_cover_blend_mode, mode, mode.label())
                                                .on_hover_text(match mode {
                                                    crate::map::tiles::OverlayBlendMode::Normal => {
                                                        "Alpha-composite this overlay above the base map."
                                                    }
                                                    crate::map::tiles::OverlayBlendMode::Multiply => {
                                                        "Multiply the overlay with the base map to preserve roads, labels, and terrain detail."
                                                    }
                                                });
                                        }
                                    })
                                    .response
                                    .on_hover_text(
                                        "Choose how this overlay is combined with the base map: Normal alpha compositing or Multiply.",
                                    );
                            });
                            land_cover_overlay_changed |= self.layers.land_cover_blend_mode != previous_blend_mode;

                            let mut opacity_pct = (self.layers.land_cover_opacity * 100.0).round() as u32;
                            let opacity_response = ui
                                .add(
                                    crate::app::ui::slider(&mut opacity_pct, 0..=100)
                                        .suffix("%")
                                        .text("Opacity"),
                                )
                                .on_hover_text(
                                    "Adjust how strongly this overlay appears without changing the underlying data.",
                                );
                            if opacity_response.changed() {
                                self.layers.land_cover_opacity = opacity_pct as f32 / 100.0;
                            }
                            land_cover_overlay_changed |= opacity_response.drag_stopped()
                                || (opacity_response.changed() && !opacity_response.dragged());
                            ui.collapsing("High-Arctic data credits", |ui| {
                                ui.hyperlink_to(
                                    "Natural Resources Canada · Land Cover of Canada 2020",
                                    "https://open.canada.ca/data/en/dataset/ee1580ab-a23d-4f86-a09b-79763677eb47",
                                ).on_hover_text("Open the Canadian land-cover dataset and its reuse terms.");
                                ui.hyperlink_to(
                                    "2021 MODIS mosaic · Rolf Simoes / OpenGeoHub",
                                    "https://doi.org/10.5281/zenodo.8338928",
                                ).on_hover_text("Open the source mosaic. RidgeCast resamples the categories for display.");
                                ui.hyperlink_to("MODIS mosaic license · CC BY-SA 4.0", "https://creativecommons.org/licenses/by-sa/4.0/")
                                    .on_hover_text("Open the license terms for the northern Greenland mosaic.");
                            }).header_response.on_hover_text("See the source and license for automatic high-Arctic land cover.");
                        }).header_response.on_hover_text("Land-cover map blending and opacity; RF clutter is configured separately.");
            }

            if self.radio_settings.propagation_settings.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
                && self.radio_settings.propagation_settings.itm_dsm.enabled()
            {
                ui.separator();
                // The DSM controls share the land-cover change flag, so they persist together.
                land_cover_overlay_changed |= ui
                        .checkbox(&mut self.layers.show_dsm_overlay, "Cached LiDAR hillshade")
                        .on_hover_text(
                            "Shows cached LiDAR surfaces and registered local surfaces, including node areas and link corridors. Gray relief shows surface elevation. This cache view does not prove which surface a particular prediction used. Viewing it does not download data; calculations can populate the cache.",
                        )
                        .changed();
                if self.layers.show_dsm_overlay {
                    egui::CollapsingHeader::new("LiDAR Hillshade Options")
                            .id_salt("dsm_hillshade_options")
                            .default_open(false)
                            .show(ui, |ui| {
                                let previous_blend_mode = self.layers.dsm_blend_mode;
                                ui.horizontal(|ui| {
                                    ui.label("Blend")
                                        .on_hover_text("How this overlay is combined with the base map.");
                                    egui::ComboBox::from_id_salt("dsm_blend")
                                        .selected_text(self.layers.dsm_blend_mode.label())
                                        .width(90.0)
                                        .show_ui(ui, |ui| {
                                            for mode in crate::map::tiles::OverlayBlendMode::ALL {
                                                ui.selectable_value(&mut self.layers.dsm_blend_mode, mode, mode.label())
                                                    .on_hover_text(match mode {
                                                        crate::map::tiles::OverlayBlendMode::Normal => {
                                                            "Alpha-composite this overlay above the base map."
                                                        }
                                                        crate::map::tiles::OverlayBlendMode::Multiply => {
                                                            "Multiply the overlay with the base map to preserve roads, labels, and terrain detail."
                                                        }
                                                    });
                                            }
                                        })
                                        .response
                                        .on_hover_text(
                                            "Choose how this overlay is combined with the base map: Normal alpha compositing or Multiply.",
                                        );
                                });
                                land_cover_overlay_changed |= self.layers.dsm_blend_mode != previous_blend_mode;

                                let previous_draw_mode = self.layers.dsm_draw_mode;
                                ui.horizontal(|ui| {
                                    ui.label("Shading")
                                        .on_hover_text("What the overlay colors: relief only, or measured height above bare earth.");
                                    egui::ComboBox::from_id_salt("dsm_draw_mode")
                                        .selected_text(self.layers.dsm_draw_mode.label())
                                        .width(170.0)
                                        .show_ui(ui, |ui| {
                                            for mode in crate::map::dsm::DsmDrawMode::ALL {
                                                ui.selectable_value(
                                                    &mut self.layers.dsm_draw_mode,
                                                    mode,
                                                    mode.label(),
                                                )
                                                .on_hover_text(mode.description());
                                            }
                                        })
                                        .response
                                        .on_hover_text(self.layers.dsm_draw_mode.description());
                                });
                                land_cover_overlay_changed |= self.layers.dsm_draw_mode != previous_draw_mode;

                                let mut opacity_pct = (self.layers.dsm_overlay_opacity * 100.0).round() as u32;
                                let response = ui
                                    .add(
                                        crate::app::ui::slider(&mut opacity_pct, 0..=100)
                                            .suffix("%")
                                            .text("Opacity"),
                                    )
                                    .on_hover_text(
                                        "Controls only the diagnostic hillshade strength. It does not alter LiDAR heights or propagation results.",
                                    );
                                if response.changed() {
                                    self.layers.dsm_overlay_opacity = opacity_pct as f32 / 100.0;
                                }
                                land_cover_overlay_changed |= response.drag_stopped()
                                    || (response.changed() && !response.dragged());
                            }).header_response.on_hover_text("Style cached LiDAR surfaces without changing measured heights or predictions.");
                }
                let status = crate::engine::itm_dsm::cache_status();
                ui.small(format!(
                        "LiDAR cache: {} on disk · {} decoded ({:.1}/{:.0} MiB)",
                        status.indexed_surfaces,
                        status.decoded_surfaces,
                        status.decoded_bytes as f64 / (1024.0 * 1024.0),
                        status.decoded_limit_bytes as f64 / (1024.0 * 1024.0),
                    ))

                    .on_hover_text(format!(
                        "Stored origins: {} blob · {} link · {} legacy/unclassified\nAttributed disk: {:.1} MiB blob · {:.1} MiB link · {:.1} MiB context · {:.1} MiB unclassified\nThis session: {} memory hits, {} disk hits, {} covering-area reuses, {} new builds, {} failures.\nLast activity: {}\n\nDecoded surfaces use a bounded LRU cache; cropped GeoTIFFs persist in the managed disk cache and compatible areas that fully cover a request are shared across node and link scopes. Disk attribution is proportional to tagged raster area because compressed bytes within one GeoTIFF cannot be measured separately.",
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
                        status.builds,
                        status.failures,
                        status.last_event,
                    ));
                ui.small(format!(
                        "Stored LiDAR: {:.1} MiB blob · {:.1} MiB context · {:.1} MiB link",
                        status.disk_blob_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_context_bytes as f64 / (1024.0 * 1024.0),
                        status.disk_link_bytes as f64 / (1024.0 * 1024.0),
                    ))
                    .on_hover_text(
                        "Actual cache-directory bytes apportioned by tagged core/context raster area. Untagged legacy surfaces remain in the total cache size and are listed in the tooltip above.",
                    );
            }

            if land_cover_overlay_changed {
                self.save_map_settings();
                ui.ctx().request_repaint();
            }
        }
        if advanced_layers {
            ui.separator();
            egui::CollapsingHeader::new("Data preparation").default_open(true).show(ui, |ui| {
            if ui.button("Terrain & Geodata Settings…").on_hover_text("Configure terrain providers, resolution, downloads, and data-source testing. Available even with terrain hidden.").clicked() { self.layers.show_terrain_settings_window = true; }
                            let area_bounds = self.map_area_bounds();
                            let has_viewport = area_bounds.is_some();
                            let terrain_areas = self.terrain_download_bounds();
                            let has_terrain_area = !terrain_areas.is_empty();
                            let mut current_bounds = None;
                            if let Some((min_lon, min_lat, max_lon, max_lat)) = area_bounds {
                                current_bounds = Some(crate::engine::terrain::RasterBounds {
                                    west: min_lon,
                                    south: min_lat,
                                    east: max_lon,
                                    north: max_lat,
                                });
                            }

                            let offline = self.terrain_manager.download_control_state()
                                == crate::engine::download_tracker::DownloadControlState::Offline;
                            let checking_area = self.downloads.download_area_count_rx.is_some();
                            let can_download = has_terrain_area && !offline && !checking_area;
                            let btn = ui.add_enabled(
                                can_download,
                                egui::Button::new(if checking_area {
                                    "Checking Visible Terrain…"
                                } else {
                                    "⬇ Download Visible Terrain"
                                }),
                            );
                            if checking_area {
                                ui.spinner();
                            }

                            // The missing-tile count runs on a worker; the result arrives on
                            // `download_area_count_rx`, whose presence also disables the button.
                            let tooltip = if !has_terrain_area {
                                "Check for missing full-detail terrain in the visible area, regardless of node coverage. Use for areas you'll work in that are away from your nodes.\n\n\
                                Pan or tilt until the camera shows a ground area.".to_string()
                            } else if offline {
                                "Check for missing full-detail terrain in the visible area, regardless of node coverage.\n\n\
                                Disabled while Work Offline is enabled in the Downloads window.".to_string()
                            } else if checking_area {
                                "Checking the terrain cache for the selected visible area.".to_string()
                            } else {
                                "Check for missing full-detail terrain in the visible area and offer to download it, regardless of node coverage. Use for areas you'll work in that are away from your nodes.".to_string()
                            };

                            if btn.on_disabled_hover_text(&tooltip).on_hover_text(tooltip).clicked() {
                                    self.check_visible_terrain(ui.ctx(), terrain_areas);
                                }

                            let checking_lc = self.downloads.land_cover_download_area_count_rx.is_some();
                            let can_dl_lc = has_viewport && !offline && !checking_lc;
                            let lc_btn = ui.add_enabled(
                                can_dl_lc,
                                egui::Button::new(if checking_lc {
                                    "Checking Visible Land Cover…"
                                } else {
                                    "⬇ Download Visible Land Cover"
                                }),
                            );
                            if checking_lc {
                                ui.spinner();
                            }

                            let lc_tooltip = if !has_viewport {
                                "Check for missing land cover available in the visible area, regardless of node coverage.\n\n\
                                Disabled because there is no active map viewport to download.".to_string()
                            } else if offline {
                                "Check for missing land cover available in the visible area, regardless of node coverage.\n\n\
                                Disabled while Work Offline is enabled in the Downloads window.".to_string()
                            } else if checking_lc {
                                "Checking the land cover cache for the selected visible area.".to_string()
                            } else {
                                "Check for missing land cover available in the visible area and offer to download it, regardless of node coverage.".to_string()
                            };

                            if lc_btn.on_disabled_hover_text(&lc_tooltip).on_hover_text(lc_tooltip).clicked()
                                && let Some(bounds) = current_bounds {
                                    let lcm = self.land_cover_manager.clone();
                                    let (tx, rx) = std::sync::mpsc::channel();
                                    self.downloads.land_cover_download_area_count_rx = Some(rx);
                                    let ctx = ui.ctx().clone();
                                    std::thread::spawn(move || {
                                        let (missing, capped, applicable) =
                                            lcm.inspect_landcover_area(bounds);
                                        let _ = tx.send(crate::app::VisibleLandCoverAvailability {
                                            bounds, missing, capped, applicable,
                                        });
                                        ctx.request_repaint();
                                    });
                                }


                if ui.button("Prepare Offline Area…")
                    .on_hover_text("Choose geographic coordinates, inspect cached terrain and land cover, and download missing tiles before working offline.")
                    .clicked()
                {
                    if let Some((west, south, east, north)) = self.map_area_bounds()
                        && self.offline_area.bounds().is_none()
                    {
                        self.offline_area.select(crate::engine::terrain::RasterBounds {
                            west, south, east, north,
                        });
                    }
                    self.offline_area.open = true;
                }

        }).header_response.on_hover_text("Download visible terrain or land cover, choose terrain sources, or prepare an area for offline work. Layer visibility does not affect these tools.");
        }
    }
}
