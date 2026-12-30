use super::*;

pub(super) struct PointDetailsEnv<'a> {
    pub(super) advanced: bool,
    pub(super) unit_system: crate::app::units::UnitSystem,
    pub(super) terrain_manager: &'a crate::engine::terrain::TerrainManager,
    pub(super) terrain_queries: &'a mut MapTerrainQueries,
    pub(super) land_cover_manager: &'a crate::engine::landcover::LandCoverManager,
    pub(super) propagation_settings: &'a crate::engine::propagation::PropagationSettings,
    pub(super) land_cover_config: &'a crate::engine::landcover::LandCoverConfig,
    pub(super) coverage_target: crate::app::coverage_hover::Lookup,
    pub(super) coverage_cache: &'a [crate::app::HexCell],
    pub(super) packet_overlay_active: bool,
    pub(super) height_study_show_impact: bool,
    pub(super) packet_delivery_last_result:
        Option<&'a std::sync::Arc<crate::app::packet_delivery::PacketDeliveryUiResult>>,
    pub(super) missing_terrain_help: &'a str,
    pub(super) point_data_check_request: &'a mut Option<(f64, f64)>,
}

pub(super) fn show_details_at_point_submenu(
    ui: &mut egui::Ui,
    lat: f64,
    lon: f64,
    env: &mut PointDetailsEnv<'_>,
) {
    ui.menu_button("Details at Point", |ui| {
        point_details::show(ui, |ui| {
            use detail_rows::{row, row_with_detail, section};

            ui.strong("Location & terrain");
            row(ui, "Latitude", format!("{lat:.5}"));
            row(ui, "Longitude", format!("{lon:.5}"));
            if ui.button("Troubleshoot data…")
                .on_hover_text("Open a cache check for this point and view source transfer results in Downloads.")
                .clicked()
            {
                *env.point_data_check_request = Some((lat, lon));
                ui.close();
            }
            let ground = env.terrain_queries.details.request(
                env.terrain_manager,
                ui.ctx(),
                (lat, lon),
                map_terrain::details,
            );
            match ground {
                Some(sample)
                    if sample.source == crate::engine::terrain::ElevationSource::Fallback =>
                {
                    row(ui, "Ground elevation", "Unavailable in cache");
                }
                Some(sample) => {
                    row_with_detail(
                        ui,
                        "Ground elevation",
                        env.unit_system.height(sample.elevation_m),
                        Some(sample.source.label()),
                    );
                }
                None => {
                    row(ui, "Ground elevation", "Checking cache…");
                }
            }

            let land_cover = env
                .land_cover_manager
                .loaded_tile_for_point(lat, lon)
                .map(|tile| tile.get_pixel(lat, lon));
            if let Some(class) = land_cover {
                let class_name =
                    crate::engine::landcover::LandCoverClass::from_value(class).label();
                row(ui, "Land cover", class_name);
            } else {
                row(ui, "Land cover", "No tile loaded");
            }

            if env.advanced {
                let measured = crate::engine::itm_dsm::cached_surface_at_with_settings(
                    lat,
                    lon,
                    env.propagation_settings,
                );
                let support = if measured.is_none() {
                    crate::engine::itm_dsm::cached_support_at_with_settings(
                        lat,
                        lon,
                        env.propagation_settings,
                    )
                } else {
                    None
                };
                if land_cover.is_some() || measured.is_some() || support.is_some() {
                    section(ui, "Surface & clutter");
                }
                if let Some(surface) = measured {
                    row(
                        ui,
                        "Surface estimate",
                        env.unit_system.height(surface.obstruction_height_m),
                    )
                    .on_hover_text("Estimated height above ground from the cached surface.");
                    ui.small(surface.evidence_description()).on_hover_text(
                        "Direct counts saturate at 255+. Donors count immediate cells. Distances bound original source cell centers and round upward to 0.1 m. They do not represent statistical confidence or laser accuracy.",
                    );
                }
                if let Some(support) = support {
                    ui.small(support.to_string()).on_hover_text(
                        "The cached crop has support metadata here but lacks a usable numeric height above ground.",
                    );
                }

                // Open water and permanent ice keep the categorical height.
                let usable = measured.filter(|surface| {
                    surface.policy_usable()
                        && env.propagation_settings.itm_dsm.enabled()
                        && env.propagation_settings.model
                            == crate::engine::propagation::PropagationModel::ItmLongleyRice
                        && !matches!(land_cover, Some(11 | 12))
                });
                if let Some(surface) = usable {
                    let response = row_with_detail(
                        ui,
                        "Cached LiDAR height",
                        env.unit_system.height(surface.obstruction_height_m),
                        Some("Height above ground under selected policy"),
                    );
                    if let Some(class) = land_cover {
                        let categorical = env.land_cover_config.clutter_height(class);
                        response.on_hover_text(format!(
                            "Height above ground from the cached surface. The land-cover table would use {}.",
                            env.unit_system.height(categorical),
                        ));
                        if let Some(dsm) = surface.dsm_elevation_m {
                            row(ui, "Surface elevation", env.unit_system.height(dsm))
                                .on_hover_text("Absolute elevation at the top of the cached surface.");
                        }
                    }
                } else if let Some(class) = land_cover {
                    row_with_detail(
                        ui,
                        "Land-cover reference height",
                        env.unit_system
                            .height(env.land_cover_config.clutter_height(class)),
                        Some("From the class settings"),
                    )
                    .on_hover_text(
                        "The assumed height for this land-cover category. A prediction may use cached LiDAR, the modeled fallback, or the surface already included in its elevation profile. See the link or coverage result for the inputs it used.",
                    );
                }

                if let Some(class) = land_cover {
                    let density = env.land_cover_config.clutter_density(class);
                    let attenuation = env.land_cover_config.clutter_attenuation_rate(class);
                    row(ui, "Clutter density", format!("{density:.0}%"));
                    row(
                        ui,
                        "Clutter attenuation",
                        env.unit_system.attenuation(attenuation),
                    );
                    if !env.propagation_settings.uses_legacy_clutter_penalty() {
                        ui.small("The active model does not use these ITM clutter-loss settings.");
                    }
                }
            }

            let coverage_target = env.coverage_target;
            if coverage_target == crate::app::coverage_hover::Lookup::Pending {
                section(ui, "Map results");
                ui.label("Map results are updating. Reopen this menu to check again.");
            }
            if let Some(cov) = coverage_target
                .ordinal()
                .and_then(|i| env.coverage_cache.get(i))
            {
                if cov.unavailable_offline {
                    if env.packet_overlay_active {
                        section(ui, "Packet Delivery");
                        row(ui, "RF estimate", "Unavailable")
                            .on_hover_text("This cell was excluded from the probability averages.");
                    } else {
                        section(ui, "RF coverage");
                        row(ui, "Status", "Missing terrain")
                            .on_hover_text(env.missing_terrain_help);
                    }
                } else if env.height_study_show_impact {
                    section(ui, "Transmitter Height Impact");
                    let gained =
                        cov.color_rgba == crate::app::height_study::HEIGHT_GAIN_COLOR;
                    row(
                        ui,
                        "Coverage",
                        if gained {
                            "Gained at higher height"
                        } else {
                            "Lost at higher height"
                        },
                    );
                    row_with_detail(
                        ui,
                        "Fade margin",
                        format!("{:.1} dB", cov.snr_db),
                        Some(if gained {
                            "Higher height"
                        } else {
                            "Baseline height"
                        }),
                    );
                } else if env.packet_overlay_active {
                    section(ui, "Packet Delivery");
                    let pct = cov.snr_db;
                    if pct <= 0.0 {
                        row_with_detail(ui, "Delivery chance", "0.0%", Some("Unreached"));
                    } else {
                        row(ui, "Delivery chance", format!("{pct:.1}%"));
                        if let (Some(owner), Some(result)) =
                            (&cov.best_unit, env.packet_delivery_last_result)
                        {
                            let contributors =
                                crate::analysis::packet_delivery::hexel_repeater_contributions(
                                    owner,
                                    &result.reachability.repeater_probs,
                                    result.config.prob_model,
                                    result.config.minimum_margin_db,
                                    result.config.minimum_success_prob,
                                );
                            if !contributors.is_empty() {
                                ui.label("Top repeaters");
                                for repeater in contributors.iter().take(3) {
                                    let factors = format!(
                                        "Node {:.0}% × Link {:.0}%",
                                        repeater.repeater_rx_prob * 100.0,
                                        repeater.link_prob * 100.0,
                                    );
                                    row_with_detail(
                                        ui,
                                        &repeater.display_name,
                                        format!("{:.1}%", repeater.combined_contribution * 100.0),
                                        Some(&factors),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    section(ui, "RF coverage");
                    if let Some(owner) = &cov.best_unit
                        && let Some(winner) = owner.nodes.get(owner.winner_index as usize)
                    {
                        row(ui, "Best site", winner.name.as_str());
                    }
                    row(ui, "Fade margin", format!("{:.1} dB", cov.snr_db));
                }
            }
        });
    })
    .response
    .on_hover_text(if env.advanced {
        "Inspect coordinates, cached terrain and surface data, clutter estimates, and results from the active map overlay."
    } else {
        "Inspect coordinates, cached terrain and land cover, and results from the active map overlay."
    });
}
