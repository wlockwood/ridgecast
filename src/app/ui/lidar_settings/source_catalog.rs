//! Dataset selection and provider browsing. No disk or network access.
use crate::engine::lidar::sources::{
    AUTOMATIC_SOURCE_ID, CatalogSnapshot, LidarSource, SourceCatalog, SourceFilter, SourceTier,
};
use crate::engine::propagation::ItmDsmSettings;
use eframe::egui;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Actions {
    pub changed: bool,
    pub reload: bool,
    pub import_local: bool,
}

pub(super) fn show(
    ui: &mut egui::Ui,
    settings: &mut ItmDsmSettings,
    snapshot: &CatalogSnapshot,
) -> Actions {
    let catalog = &snapshot.catalog;
    let mut actions = Actions::default();
    let mut automatic = settings.catalog_source_id.as_deref() == Some(AUTOMATIC_SOURCE_ID);
    let previous = automatic;
    egui::ComboBox::from_label("Source selection")
        .selected_text(if automatic { "Automatic — state/province first" } else { "Use one source only" })
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut automatic, true, "Automatic — state/province first")
                .on_hover_text("Try enabled regional providers for the calculation area, then use national providers for missing coverage or failed sources.");
            ui.selectable_value(&mut automatic, false, "Use one source only")
                .on_hover_text("Use the active provider for all LiDAR requests. Expand Browse other sources to choose a different provider.");
        }).response.on_hover_text("Choose automatic regional-first acquisition or a single-provider override.");
    if automatic != previous {
        settings.catalog_source_id = automatic.then(|| AUTOMATIC_SOURCE_ID.to_owned());
        actions.changed = true;
    }
    if automatic {
        ui.small("State/province providers first → national providers for gaps or failures.");
    } else {
        show_manual_sources(ui, settings, catalog, &mut actions);
    }

    egui::CollapsingHeader::new("Source catalog settings").show(ui, |ui| {
        ui.small(snapshot.origin.as_ref().map_or_else(|| "Using bundled source definitions".to_owned(), |path| format!("Source definitions: {}", path.display())));
        actions.reload = ui.add_enabled(!snapshot.loading, egui::Button::new("Reload source definitions"))
            .on_hover_text("Reload lidar_sources.json in the background. Invalid edits keep the previous valid catalog. Source tier, enabled and routing_order fields control automatic routing.").clicked();
    }).header_response.on_hover_text("Reload edited provider definitions, enablement and priority without restarting RidgeCast.");
    if let Some(warning) = &snapshot.warning {
        ui.colored_label(egui::Color32::YELLOW, warning);
    }
    actions
}

fn show_manual_sources(
    ui: &mut egui::Ui,
    settings: &mut ItmDsmSettings,
    catalog: &SourceCatalog,
    actions: &mut Actions,
) {
    let active = match settings.catalog_source_id.as_deref() {
        Some(id) => catalog.source(id),
        None => catalog.native_source(settings.dsm_source),
    };
    if let Some(source) = active {
        egui::CollapsingHeader::new(format!("Only source: {}", source.name))
            .id_salt(("active-lidar-source", &source.id))
            .show(ui, |ui| provider_details(ui, settings, source, actions))
            .header_response
            .on_hover_text("Inspect the active provider's coverage, access and delivery settings.");
    } else {
        ui.label("Only source: Unavailable provider");
    }
    ui.small("Provider fallback is off in this mode.");

    let filter_key = ui.id().with("lidar-region-filter");
    let detail_key = ui.id().with("lidar-source-details");
    egui::CollapsingHeader::new("Browse other sources")
        .show(ui, |ui| {
            let mut filter = ui
                .data(|data| data.get_temp::<SourceFilter>(filter_key))
                .unwrap_or_default();
            if let SourceFilter::State(code) = &filter
                && catalog.state(code).is_none()
            {
                filter = SourceFilter::All;
            }
            let active_id = active.map(|source| source.id.as_str());
            let mut selected = ui
                .data(|data| data.get_temp::<String>(detail_key))
                .filter(|id| Some(id.as_str()) != active_id && catalog.source(id).is_some());

            ui.group(|ui| {
                ui.strong("State / province sources");
                egui::ComboBox::from_label("Browse region")
                    .selected_text(match &filter {
                        SourceFilter::State(code) => catalog
                            .state(code)
                            .map_or("All states / provinces", |s| s.name.as_str()),
                        _ => "All states / provinces",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut filter,
                            SourceFilter::All,
                            "All states / provinces",
                        )
                        .on_hover_text("Inspect providers across all regions.");
                        for state in &catalog.states {
                            ui.selectable_value(
                                &mut filter,
                                SourceFilter::State(state.selector_id()),
                                format!("{} ({})", state.name, state.selector_id()),
                            )
                            .on_hover_text("Inspect providers listed for this state or province.");
                        }
                    })
                    .response
                    .on_hover_text("Filter the state and province provider list.");
                let providers: Vec<_> = catalog
                    .sources_for_filter(&filter, false)
                    .into_iter()
                    .filter(|source| {
                        catalog.source_tier(source) == SourceTier::Regional
                            && Some(source.id.as_str()) != active_id
                    })
                    .collect();
                provider_list(
                    ui,
                    "regional-providers",
                    SourceTier::Regional,
                    &providers,
                    &mut selected,
                );
            });
            ui.group(|ui| {
                ui.strong("National sources");
                let providers: Vec<_> = catalog
                    .sources_for_filter(&SourceFilter::National, true)
                    .into_iter()
                    .filter(|source| Some(source.id.as_str()) != active_id)
                    .collect();
                provider_list(
                    ui,
                    "national-providers",
                    SourceTier::National,
                    &providers,
                    &mut selected,
                );
            });
            if let Some(source) = selected.as_deref().and_then(|id| catalog.source(id)) {
                ui.group(|ui| {
                    ui.strong(&source.name);
                    if source.acquisition_adapter().is_some()
                        && ui
                            .button("Use only this source")
                            .on_hover_text(
                                "Make this the active LiDAR provider for new calculations.",
                            )
                            .clicked()
                    {
                        actions.changed |= select_source(settings, source);
                        selected = None;
                    }
                    provider_details(ui, settings, source, actions);
                });
            }
            ui.data_mut(|data| {
                data.insert_temp(filter_key, filter);
                if let Some(id) = selected {
                    data.insert_temp(detail_key, id);
                } else {
                    data.remove::<String>(detail_key);
                }
            });
        })
        .header_response
        .on_hover_text("Browse and select a different LiDAR provider.");
}

fn provider_details(
    ui: &mut egui::Ui,
    settings: &mut ItmDsmSettings,
    source: &LidarSource,
    actions: &mut Actions,
) {
    ui.label(&source.description);
    ui.small(&source.coverage.notes);
    ui.small(format!(
        "{} · {} · {}",
        source.provider,
        source.formats.join(", "),
        availability(source)
    ));
    ui.small(format!(
        "Access: {} · {}",
        source.access.cost, source.access.authentication
    ))
    .on_hover_text(&source.access.licensing);
    ui.small(&source.ground.notes);
    ui.hyperlink_to("Provider documentation", &source.access.documentation_url)
        .on_hover_text("Open the provider's coverage, licensing and access documentation.");
    if matches!(source.product.as_str(), "dsm" | "mixed") && ui.button("Import local surfaces…")
        .on_hover_text("Import downloaded compatible surface/ground rasters using the local data workflow.").clicked() {
        actions.import_local = true;
    }
    egui::CollapsingHeader::new("Quality and coverage details")
        .id_salt((&source.id, "quality"))
        .show(ui, |ui| {
            ui.small(format!(
                "Resolution: {} · CRS: {}",
                source
                    .quality
                    .resolution_m
                    .map_or_else(|| "varies".to_owned(), |r| format!("{r} m")),
                source.quality.horizontal_crs
            ));
            ui.small(format!(
                "Vertical reference: {} · {}",
                source.quality.vertical_datum, source.quality.vertical_units
            ));
            ui.small(format!(
                "Evidence: {} · {}",
                source.verification.level, source.verification.checked_on
            ))
            .on_hover_text(&source.verification.notes);
            if let Some(reason) =
                crate::engine::lidar::remote::discovery::unsupported_reason(source)
            {
                ui.small(reason);
            }
            for caution in &source.cautions {
                ui.small(caution);
            }
        })
        .header_response
        .on_hover_text(
            "Inspect source resolution, reference systems, verification and known limitations.",
        );
    actions.changed |= delivery_settings(ui, settings, source);
}

fn availability(source: &LidarSource) -> &'static str {
    if !source.enabled {
        "Disabled in catalog"
    } else if source.acquisition_adapter().is_some() {
        "Available"
    } else {
        "Requires setup"
    }
}

fn provider_list(
    ui: &mut egui::Ui,
    id: &str,
    tier: SourceTier,
    providers: &[&LidarSource],
    selected: &mut Option<String>,
) {
    ui.small(format!(
        "{} providers · {} available",
        providers.len(),
        providers
            .iter()
            .filter(|s| s.enabled && s.acquisition_adapter().is_some())
            .count()
    ));
    if providers.is_empty() {
        ui.label("No other providers listed here.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(160.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for source in providers {
                ui.push_id(&source.id, |ui| {
                    if ui
                        .selectable_label(
                            selected.as_deref() == Some(source.id.as_str()),
                            &source.name,
                        )
                        .on_hover_text(format!(
                            "{}\n{}",
                            source.description, source.integration.reason
                        ))
                        .clicked()
                    {
                        *selected = Some(source.id.clone());
                    }
                    ui.small(format!(
                        "{} · {}",
                        availability(source),
                        if tier == SourceTier::National || source.coverage.regions.is_empty() {
                            source.coverage.countries.join(", ")
                        } else {
                            source.coverage.regions.join(", ")
                        }
                    ));
                });
            }
        });
}

fn select_source(settings: &mut ItmDsmSettings, source: &LidarSource) -> bool {
    let previous = settings.clone();
    if let Some(provider) = source.native_provider() {
        settings.dsm_source = provider;
        settings.catalog_source_id = None;
    } else {
        settings.catalog_source_id = Some(source.id.clone());
    }
    previous != *settings
}

fn delivery_settings(
    ui: &mut egui::Ui,
    settings: &mut ItmDsmSettings,
    source: &LidarSource,
) -> bool {
    let mut changed = false;
    egui::CollapsingHeader::new("Advanced delivery settings").id_salt((&source.id, "delivery"))
        .show(ui, |ui| {
            ui.small("These endpoints must serve the same dataset. To choose a different provider, expand Browse other sources.");
            ui.small(&source.delivery.notes);
            let preferences = &mut settings.source_mirrors;
            let native = source.native_provider();
            let mut mirrors = native.map_or_else(|| preferences.effective_catalog(&source.id), |provider| preferences.effective(provider));
            let (edited, committed) = super::mirror_list_ui(ui, &mut mirrors);
            if edited {
                if let Some(provider) = native { preferences.set(provider, Some(mirrors)); }
                else { preferences.catalog_sources.insert(source.id.clone(), mirrors); }
            }
            changed |= committed;
            if ui.button("Use provider delivery defaults").on_hover_text("Remove endpoint overrides for this provider. This does not change source selection or clear cached data.").clicked() {
                if let Some(provider) = native { preferences.set(provider, None); }
                else { preferences.catalog_sources.remove(&source.id); }
                changed = true;
            }
        }).header_response.on_hover_text("Advanced: edit equivalent download endpoints for this provider. This is separate from regional/national fallback.");
    changed
}
