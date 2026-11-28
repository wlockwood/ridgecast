use super::*;
use crate::app::test_frame::RunTestFrame;
use crate::engine::lidar::sources::SourceCatalog;
use std::sync::Arc;

fn fixture() -> (CatalogSnapshot, ItmDsmSettings) {
    let catalog = SourceCatalog::parse(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    (
        CatalogSnapshot {
            catalog: Arc::new(catalog),
            origin: None,
            warning: None,
            loading: false,
        },
        ItmDsmSettings {
            catalog_source_id: Some(AUTOMATIC_SOURCE_ID.into()),
            ..Default::default()
        },
    )
}

fn frame(
    ctx: &egui::Context,
    snapshot: &CatalogSnapshot,
    settings: &mut ItmDsmSettings,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Actions) {
    let mut actions = Actions::default();
    let output = ctx.run_test_frame(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(560., 1200.),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            ui.data_mut(|data| {
                data.insert_temp(
                    ui.id().with("lidar-region-filter"),
                    SourceFilter::State("US-WA".into()),
                )
            });
            actions = show(ui, settings, snapshot);
        },
    );
    (output, actions)
}

fn visible_text(output: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
    output.shapes.iter().find_map(|shape| match &shape.shape {
        egui::Shape::Text(text) if text.galley.text().contains(label) => {
            let center = text.pos + text.galley.size() * 0.5;
            shape.clip_rect.contains(center).then_some(center)
        }
        _ => None,
    })
}

fn click(
    ctx: &egui::Context,
    snapshot: &CatalogSnapshot,
    settings: &mut ItmDsmSettings,
    label: &str,
) -> Actions {
    let point = visible_text(&settled_output(ctx, snapshot, settings), label)
        .unwrap_or_else(|| panic!("unreachable control: {label}"));
    let mut actions = Actions::default();
    for pressed in [true, false] {
        actions = frame(
            ctx,
            snapshot,
            settings,
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        )
        .1;
    }
    actions
}

fn settled_output(
    ctx: &egui::Context,
    snapshot: &CatalogSnapshot,
    settings: &mut ItmDsmSettings,
) -> egui::FullOutput {
    let mut output = None;
    for _ in 0..3 {
        output = Some(frame(ctx, snapshot, settings, vec![]).0);
    }
    output.unwrap()
}

#[test]
fn automatic_hides_provider_browsing() {
    let (snapshot, mut settings) = fixture();
    let ctx = egui::Context::default();
    let output = settled_output(&ctx, &snapshot, &mut settings);
    let wa_name = &snapshot.catalog.source("wa-dnr-pointcloud").unwrap().name;
    let usgs_name = &snapshot.catalog.source("usgs-3dep-ept").unwrap().name;
    assert!(visible_text(&output, wa_name).is_none());
    assert!(visible_text(&output, usgs_name).is_none());
    assert!(visible_text(&output, "Browse other sources").is_none());
}

#[test]
fn manual_mode_keeps_active_source_visible_with_other_sources_collapsed() {
    let (snapshot, mut settings) = fixture();
    settings.catalog_source_id = Some("wa-dnr-pointcloud".into());
    let ctx = egui::Context::default();
    let wa_name = &snapshot.catalog.source("wa-dnr-pointcloud").unwrap().name;
    let usgs_name = &snapshot.catalog.source("usgs-3dep-ept").unwrap().name;
    let output = settled_output(&ctx, &snapshot, &mut settings);
    assert!(visible_text(&output, wa_name).is_some());
    assert!(visible_text(&output, usgs_name).is_none());

    click(&ctx, &snapshot, &mut settings, "Browse other sources");
    let output = settled_output(&ctx, &snapshot, &mut settings);
    let regional = visible_text(&output, "State / province sources").unwrap();
    let national = visible_text(&output, "National sources").unwrap();
    assert!(regional.y < national.y);
    assert!(national.y < visible_text(&output, usgs_name).unwrap().y);
    assert!(visible_text(&output, "Add mirror").is_none());
}

#[test]
fn inspecting_provider_does_not_select_it_and_explicit_override_does() {
    let (snapshot, mut settings) = fixture();
    let ctx = egui::Context::default();
    let wa_name = &snapshot.catalog.source("wa-dnr-pointcloud").unwrap().name;
    click(
        &ctx,
        &snapshot,
        &mut settings,
        "Automatic — state/province first",
    );
    let actions = click(&ctx, &snapshot, &mut settings, "Use one source only");
    assert!(actions.changed);
    click(&ctx, &snapshot, &mut settings, "Browse other sources");
    let actions = click(&ctx, &snapshot, &mut settings, wa_name);
    assert!(!actions.changed);
    assert_eq!(settings.catalog_source_id, None);
    let actions = click(&ctx, &snapshot, &mut settings, "Use only this source");
    assert!(actions.changed);
    assert_eq!(
        settings.catalog_source_id.as_deref(),
        Some("wa-dnr-pointcloud")
    );
    let output = settled_output(&ctx, &snapshot, &mut settings);
    assert!(visible_text(&output, &format!("Only source: {wa_name}")).is_some());

    click(&ctx, &snapshot, &mut settings, "Use one source only");
    let actions = click(
        &ctx,
        &snapshot,
        &mut settings,
        "Automatic — state/province first",
    );
    assert!(actions.changed);
    let output = settled_output(&ctx, &snapshot, &mut settings);
    assert!(visible_text(&output, wa_name).is_none());
    assert!(visible_text(&output, "Browse other sources").is_none());
}
