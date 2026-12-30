use super::*;
use crate::app::bulk_parse::columns::TableMapping;
use crate::app::bulk_parse::{BulkParseManager, BulkParseStatus};
use crate::app::test_frame::RunTestFrame;

#[test]
fn recent_online_titles_show_the_host_when_ambiguous() {
    use crate::{app::OnlineAccess, config::RecentNetwork};
    let west = RecentNetwork::verified(
        "west.ridgecast-online".into(),
        "Hilltop",
        "https://west.example.org",
        OnlineAccess::Edit,
    );
    let east = RecentNetwork::verified(
        "east.ridgecast-online".into(),
        "Hilltop",
        "https://east.example.org",
        OnlineAccess::Publisher,
    );
    let local = RecentNetwork::Path("projects/local.yaml".into());
    assert_eq!(
        recent_network_label(&west, std::slice::from_ref(&west)),
        "Hilltop · Can edit"
    );
    let entries = [east.clone(), west.clone(), local.clone()];
    assert_eq!(
        recent_network_label(&west, &entries),
        "Hilltop · Can edit · https://west.example.org"
    );
    assert_eq!(
        recent_network_label(&east, &entries),
        "Hilltop · Publisher · https://east.example.org"
    );
    assert_eq!(recent_network_label(&local, &entries), "local.yaml");
}

#[test]
fn calculation_meters_keep_their_positions_when_readouts_change() {
    let ctx = egui::Context::default();
    let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
        let meters = |ui: &mut egui::Ui, links_active, coverage_text| {
            ui.horizontal(|ui| {
                ui.label("Links");
                if links_active {
                    status_progress(ui, 0.2, "20% · ~1m23s left".into());
                } else {
                    status_readout(ui, "Calculated (8234)");
                }
                ui.separator();
                ui.label("Coverage");
                let coverage = status_progress(ui, 0.8, coverage_text).rect;
                ui.separator();
                ui.label("Ham links");
                let ham_links = status_progress(ui, 0.5, "50%".into()).rect;
                (coverage.x_range(), ham_links.x_range())
            })
            .inner
        };
        let during_links = meters(ui, true, "80% · ~159s left".into());
        let after_links = meters(ui, false, "Assembling map".into());
        assert_eq!(during_links, after_links);
    });
}

#[test]
fn bulk_add_large_csv_renders_bounded_preview_and_collapsible_sections() {
    let mut csv = String::from("Name,Latitude,Longitude,Point of contact,Notes\n");
    for i in 0..2_500 {
        csv.push_str(&format!(
            "Site {i:04},{:.5},{:.5},\"Contact {i}, Team\",\"{}\"\n",
            45.0 + (i as f64) * 0.0001,
            -122.0 + (i as f64) * 0.0001,
            "wide_note_".repeat(12),
        ));
    }

    let mut mgr = BulkParseManager::default();
    mgr.text_rev += 1;
    mgr.pattern_rev += 1;
    let table = TableMapping {
        delimiter: Delimiter::Comma,
        has_header: true,
        columns: vec![
            ColumnMapping::Tag("name"),
            ColumnMapping::Tag("lat"),
            ColumnMapping::Tag("lon"),
            ColumnMapping::Attribute("Point of contact".into()),
            ColumnMapping::Attribute("Notes".into()),
        ],
    };

    let ctx = egui::Context::default();
    ctx.options_mut(|options| options.warn_on_id_clash = true);

    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let input = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };

    let mut final_res = None;
    let mut final_rect = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    for _ in 0..250 {
        let summary = mgr.input_summary.get(&csv, mgr.text_rev).clone();
        assert!(summary.is_large);
        assert_eq!(summary.suggested_table_delimiter, Some(Delimiter::Comma));

        let status = mgr.update(BulkParseSource::Table(&table), &csv, &ctx);
        let (res, is_pending) = match &status {
            BulkParseStatus::Ready(r) => (Some(r.clone()), false),
            BulkParseStatus::Pending => (mgr.cached_result(), true),
        };

        let _ = ctx.run_test_frame(input.clone(), |ui| {
            let win_resp = window_layout::fit_to_contents(
                egui::Window::new("Bulk Add Nodes by Coordinates")
                    .min_width(480.0)
                    .default_width(680.0)
                    .max_width((ui.ctx().content_rect().width() - 32.0).max(480.0)),
                ui.ctx(),
            )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        let input_title = match summary
                            .exact_line_count
                            .or_else(|| res.as_ref().map(|r| r.input_line_count))
                        {
                            Some(lines) => format!(
                                "Input Data ({lines} lines, {})",
                                format_byte_size(summary.byte_len)
                            ),
                            None => {
                                format!("Input Data ({})", format_byte_size(summary.byte_len))
                            }
                        };
                        egui::CollapsingHeader::new(input_title)
                            .id_salt("bulk_add_section_input")
                            .default_open(true)
                            .show(ui, |ui| {
                                render_bulk_large_preview(
                                    ui,
                                    &summary,
                                    res.as_ref().map(|r| r.input_line_count),
                                );
                            });
                        let preview_title = if is_pending {
                            "Preview (Parsing…)".to_string()
                        } else if let Some(r) = &res {
                            format!("Preview ({} valid node(s))", r.valid_nodes.len())
                        } else {
                            "Preview".to_string()
                        };
                        egui::CollapsingHeader::new(preview_title)
                            .id_salt("bulk_add_section_preview")
                            .default_open(true)
                            .show(ui, |ui| {
                                if let Some(r) = &res {
                                    ui.label(format!("Matched {}", r.valid_nodes.len()));
                                }
                            });
                    },
                    |ui| {
                        let _ = ui.button("Add Nodes");
                    },
                );
            });
            final_rect = win_resp.map(|w| w.response.rect);
        });

        if !is_pending && let Some(r) = res {
            final_res = Some(r);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "large CSV parse timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let res = final_res.expect("expected completed parse");
    assert_eq!(res.valid_nodes.len(), 2_500);
    let rect = final_rect.expect("window rendered");
    assert!(rect.width() <= 720.0, "window grew too wide: {rect:?}");
    assert!(
        rect.height() <= screen.height(),
        "window overflowed screen: {rect:?}"
    );
}
