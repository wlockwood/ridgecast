use super::*;
use crate::app::test_frame::RunTestFrame;

// Frozen original legend rendering. Corrected mode changes only the atlas
// dimensions used to normalize existing pixel-coordinate glyph UVs.
fn legacy_legend(
    target: &mut Canvas<'_>,
    request: &LegendRequest,
    mask: &CoverageMask,
    scale: f32,
    egui_ctx: &egui::Context,
    correct_dimensions: bool,
) -> LegendOutcome {
    let wants_summary = request
        .summary
        .as_ref()
        .is_some_and(|lines| !lines.is_empty());
    if (request.entries.is_empty() && !wants_summary) || !target.is_consistent() {
        return LegendOutcome::default();
    }
    let scale = scale.max(0.1);
    let canvas = target.size();
    let padding = CARD_PADDING * scale;
    let entry_gap = ENTRY_GAP * scale;
    let text_color =
        egui::Color32::from_rgba_unmultiplied(CARD_TEXT.0, CARD_TEXT.1, CARD_TEXT.2, CARD_TEXT.3);

    let mut outcome = LegendOutcome::default();

    egui_ctx.fonts_mut(|fonts| {
        let mut tessellator = egui::epaint::Tessellator::new(
            1.0,
            egui::epaint::TessellationOptions::default(),
            fonts.font_image_size(),
            Default::default(),
        );

        let mut lay_out_lines = |lines: &[String]| -> Vec<Arc<egui::Galley>> {
            lines
                .iter()
                .enumerate()
                .map(|(index, line)| {
                    let size = if index == 0 {
                        FONT_SIZE * TITLE_SCALE * scale
                    } else {
                        FONT_SIZE * scale
                    };
                    fonts.layout_no_wrap(line.clone(), egui::FontId::proportional(size), text_color)
                })
                .collect()
        };

        let laid_out: Vec<LaidOutEntry> = request
            .entries
            .iter()
            .filter(|entry| !entry.lines.is_empty())
            .map(|entry| {
                let galleys = lay_out_lines(&entry.lines);
                let block = block_size(&galleys);
                LaidOutEntry {
                    entry,
                    galleys,
                    size: (block.0 + padding * 2.0, block.1 + padding * 2.0),
                }
            })
            .collect();

        let summary = request
            .summary
            .as_ref()
            .filter(|lines| !lines.is_empty())
            .map(|lines| {
                let galleys = lay_out_lines(lines);
                let block = block_size(&galleys);
                (galleys, (block.0 + padding * 2.0, block.1 + padding * 2.0))
            });

        if laid_out.is_empty() && summary.is_none() {
            return;
        }
        // Every glyph the legend uses is in the atlas now that the galleys are
        // laid out, so one snapshot of the font image serves every card.
        let font_image = fonts.image();
        if correct_dimensions {
            tessellator = egui::epaint::Tessellator::new(
                1.0,
                Default::default(),
                font_image.size,
                Default::default(),
            );
        }

        // The summary card goes down first and its rectangle is handed to the
        // site placement as occupied. Done the other way round, a single box
        // and the summary would both chase the same emptiest patch and the
        // second would have to settle for somewhere worse.
        let mut reserved: Vec<Rect> = Vec::new();
        if let Some((galleys, size)) = &summary {
            match place_box(mask, *size, canvas, &[]) {
                Some(rect) => {
                    draw_card(target, rect, scale);
                    draw_block(
                        target,
                        &mut tessellator,
                        &font_image,
                        TextBlock {
                            galleys,
                            left: rect.min_x + padding,
                            top: rect.min_y + padding,
                            inner_width: size.0 - padding * 2.0,
                        },
                        text_color,
                    );
                    reserved.push(rect);
                }
                None => outcome.summary_skipped = true,
            }
        }

        if laid_out.is_empty() {
            return;
        }

        {
            let inner_width = laid_out
                .iter()
                .map(|entry| entry.size.0 - padding * 2.0)
                .fold(0.0f32, f32::max);
            let inner_height: f32 = laid_out
                .iter()
                .map(|entry| entry.size.1 - padding * 2.0)
                .sum::<f32>()
                + entry_gap * (laid_out.len().saturating_sub(1)) as f32;
            let card = (inner_width + padding * 2.0, inner_height + padding * 2.0);

            let Some(rect) = place_box(mask, card, canvas, &reserved) else {
                outcome.skipped = laid_out.len();
                return;
            };
            draw_card(target, rect, scale);

            let mut cursor_y = rect.min_y + padding;
            for (index, entry) in laid_out.iter().enumerate() {
                if index > 0 {
                    cursor_y += entry_gap;
                }
                draw_block(
                    target,
                    &mut tessellator,
                    &font_image,
                    TextBlock {
                        galleys: &entry.galleys,
                        left: rect.min_x + padding,
                        top: cursor_y,
                        inner_width,
                    },
                    text_color,
                );
                cursor_y += entry.size.1 - padding * 2.0;
            }
            outcome.drawn = laid_out.len();
        }
    });

    outcome
}

/// A context that has run one frame; `fonts_mut` panics before the first.
fn context() -> egui::Context {
    let ctx = egui::Context::default();
    let _ = ctx.run_test_frame(Default::default(), |_| {});
    ctx
}
fn fixture(style: LegendStyle) -> (ViewportGeometry, LegendRequest, CoverageMask) {
    let geometry = ViewportGeometry {
        world_size: 1024.0,
        x0: 0.0,
        y0: 0.0,
        width: 1024,
        height: 1024,
    };
    let request = LegendRequest {
        style,
        entries: vec![LegendEntry {
            lon: 0.0,
            lat: 0.0,
            lines: vec!["Évora Ω Ж".into(), "100 MHz • 12 m".into()],
        }],
        summary: Some(vec!["Coverage ∑".into(), "10 km²".into()]),
    };
    let mask = CoverageMask::build(&geometry, &[], &[], 8.0);
    (geometry, request, mask)
}
#[test]
fn cold_legend_atlas_growth_matches_correct_dimension_oracle() {
    let (geometry, request, mask) = fixture(LegendStyle::Box);
    let ctx = context();
    let initial = ctx.fonts(|fonts| fonts.font_image_size());
    let mut baseline = vec![255; 1024 * 1024 * 4];
    let old_outcome = legacy_legend(
        &mut Canvas::new(&mut baseline, 1024, 1024),
        &request,
        &mask,
        8.0,
        &ctx,
        false,
    );
    let final_size = ctx.fonts(|fonts| fonts.font_image_size());
    let mut expected = vec![255; baseline.len()];
    let outcome = legacy_legend(
        &mut Canvas::new(&mut expected, 1024, 1024),
        &request,
        &mask,
        8.0,
        &context(),
        true,
    );
    assert_eq!(old_outcome.drawn, 1);
    assert_eq!(outcome.drawn, old_outcome.drawn);
    assert!(!outcome.summary_skipped);
    assert_ne!(initial, final_size);
    let mismatch = baseline
        .iter()
        .zip(&expected)
        .filter(|(a, b)| a != b)
        .count();
    println!(
        "legend cold atlas {initial:?} -> {final_size:?}; legacy/correct differing RGBA bytes={mismatch}"
    );
    assert!(mismatch > 0);
    let mut actual = vec![255; baseline.len()];
    draw_legend(
        &mut Canvas::new(&mut actual, 1024, 1024),
        &geometry,
        &request,
        &mask,
        8.0,
        &context(),
    );
    assert_eq!(
        actual.iter().zip(&expected).filter(|(a, b)| a != b).count(),
        0
    );
}

/// Test-only callback run by `draw_legend` just before rasterizing, used to prove the font lock
/// is not held there. Thread-local so parallel tests don't see each other's hook.
type RasterHook = Box<dyn FnMut()>;
thread_local! {
    static RASTER_HOOK: std::cell::RefCell<Option<RasterHook>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn before_raster() {
    RASTER_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook();
        }
    });
}
/// Lays out every legend line once so the glyph atlas is already grown when the legend is drawn.
fn warm(ctx: &egui::Context, request: &LegendRequest, scale: f32) {
    ctx.fonts_mut(|fonts| {
        for lines in request
            .entries
            .iter()
            .map(|entry| {
                let site_scale = if request.style == LegendStyle::Callout {
                    1.0
                } else {
                    scale
                };
                (&entry.lines, site_scale)
            })
            .chain(request.summary.iter().map(|lines| (lines, scale)))
        {
            let (lines, scale) = lines;
            for (index, line) in lines.iter().enumerate() {
                let scale = scale.max(0.1);
                let size = if index == 0 {
                    FONT_SIZE * TITLE_SCALE * scale
                } else {
                    FONT_SIZE * scale
                };
                fonts.layout_no_wrap(
                    line.clone(),
                    egui::FontId::proportional(size),
                    egui::Color32::from_rgb(CARD_TEXT.0, CARD_TEXT.1, CARD_TEXT.2),
                );
            }
        }
    });
}
#[test]
fn warm_and_cold_box_callout_summary_pixels_and_outcomes_match_oracle() {
    let mut count = 0;
    for style in [LegendStyle::Box, LegendStyle::Callout] {
        for scale in [0.1, 1.0, 2.0, 4.0, 8.0] {
            for prewarm in [false, true] {
                let (geometry, mut request, mask) = fixture(style);
                request.entries.push(LegendEntry {
                    lon: 1.0,
                    lat: 1.0,
                    lines: vec!["Nearby α".into(), "20 m".into()],
                });
                request.entries.push(LegendEntry {
                    lon: 300.0,
                    lat: 0.0,
                    lines: vec!["Outside".into()],
                });
                request.entries.push(LegendEntry {
                    lon: 0.0,
                    lat: 0.0,
                    lines: vec![],
                });
                let ctx = context();
                let oracle_ctx = context();
                if prewarm {
                    warm(&ctx, &request, scale);
                    warm(&oracle_ctx, &request, scale);
                }
                let mut actual = vec![255; 1024 * 1024 * 4];
                let mut expected = actual.clone();
                let mut oracle = Canvas::new(&mut expected, 1024, 1024);
                let expected_outcome = if style == LegendStyle::Box {
                    legacy_legend(&mut oracle, &request, &mask, scale, &oracle_ctx, !prewarm)
                } else {
                    warm(&oracle_ctx, &request, scale);
                    draw_legend(&mut oracle, &geometry, &request, &mask, scale, &oracle_ctx)
                };
                let outcome = draw_legend(
                    &mut Canvas::new(&mut actual, 1024, 1024),
                    &geometry,
                    &request,
                    &mask,
                    scale,
                    &ctx,
                );
                assert_eq!(
                    (outcome.drawn, outcome.skipped, outcome.summary_skipped),
                    (
                        expected_outcome.drawn,
                        expected_outcome.skipped,
                        expected_outcome.summary_skipped
                    )
                );
                assert_eq!(
                    actual.iter().zip(&expected).filter(|(a, b)| a != b).count(),
                    0,
                    "{style:?} scale={scale} warm={prewarm}"
                );
                count += 1;
            }
        }
    }
    println!("exact legend RGBA and outcome equivalence: {count} warm/cold/style/scale cases");
}
#[test]
fn legend_placement_and_raster_can_access_live_font_context() {
    let (geometry, request, mask) = fixture(LegendStyle::Box);
    let ctx = context();
    let other = ctx.clone();
    RASTER_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let other = other.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                other.fonts_mut(|fonts| {
                    let _ = fonts.font_image_size();
                });
                tx.send(()).unwrap();
            });
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("legend must release font lock before placement/raster");
            worker.join().unwrap();
        }))
    });
    let mut actual = vec![255; 1024 * 1024 * 4];
    let outcome = draw_legend(
        &mut Canvas::new(&mut actual, 1024, 1024),
        &geometry,
        &request,
        &mask,
        8.0,
        &ctx,
    );
    RASTER_HOOK.with_borrow_mut(|hook| *hook = None);
    assert_eq!(outcome.drawn, 1);
}

#[test]
fn ordinary_cold_legend_without_atlas_growth_matches_legacy() {
    let (geometry, request, mask) = fixture(LegendStyle::Box);
    let ctx = context();
    let before = ctx.fonts(|fonts| fonts.font_image_size());
    let mut expected = vec![255; 1024 * 1024 * 4];
    let old = legacy_legend(
        &mut Canvas::new(&mut expected, 1024, 1024),
        &request,
        &mask,
        2.0,
        &ctx,
        false,
    );
    assert_eq!(ctx.fonts(|fonts| fonts.font_image_size()), before);
    let mut actual = vec![255; expected.len()];
    let new = draw_legend(
        &mut Canvas::new(&mut actual, 1024, 1024),
        &geometry,
        &request,
        &mask,
        2.0,
        &context(),
    );
    assert_eq!(actual, expected);
    assert_eq!(
        (old.drawn, old.skipped, old.summary_skipped),
        (new.drawn, new.skipped, new.summary_skipped)
    );
}
