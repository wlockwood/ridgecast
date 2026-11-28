use super::*;
use crate::app::test_frame::RunTestFrame;
use std::cell::RefCell;
use std::time::Instant;

/// Milestones `draw_site_labels` and the raster helpers report under `cfg(test)`, in the order
/// they happen. Tests assert on the sequence (e.g. layout inside the font lock, raster after it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Filter,
    PillRow,
    TextRow,
    LockEntered,
    LockReleased,
    Layout,
    Snapshot(usize),
    Raster,
}
type Hook = Box<dyn FnMut(Event)>;
thread_local! {
    static EVENTS: RefCell<Vec<(Event, Instant)>> = const { RefCell::new(Vec::new()) };
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    static LEGACY_LOCK_TIME: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}
/// Logs an event with a timestamp and forwards it to the installed hook, so a test can react
/// (for example cancel) at an exact point. Thread-local, so parallel tests stay independent.
pub(super) fn record(event: Event) {
    EVENTS.with_borrow_mut(|events| events.push((event, Instant::now())));
    HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(event);
        }
    });
}
fn events() -> Vec<(Event, Instant)> {
    EVENTS.with_borrow_mut(std::mem::take)
}
fn context() -> egui::Context {
    let ctx = egui::Context::default();
    let _ = ctx.run_test_frame(Default::default(), |_| {});
    ctx
}
fn geometry() -> ViewportGeometry {
    ViewportGeometry {
        world_size: 1024.0,
        x0: 192.0,
        y0: 272.0,
        width: 640,
        height: 480,
    }
}
/// A label whose marker lands at canvas pixel (`x`, `y`) of `geometry()`, found by inverting the
/// web-mercator projection.
fn label(text: impl Into<String>, x: f64, y: f64) -> ExportLabel {
    let g = geometry();
    ExportLabel {
        lon: (x + g.x0) / g.world_size * 360.0 - 180.0,
        lat: (std::f64::consts::PI * (1.0 - 2.0 * (y + g.y0) / g.world_size))
            .sinh()
            .atan()
            .to_degrees(),
        text: text.into(),
        bg_color: (20, 30, 70, 180),
        text_color: (240, 210, 170, 255),
    }
}
fn canvas() -> Vec<u8> {
    vec![255; 640 * 480 * 4]
}
/// Lays out every label once so the font atlas already holds its glyphs and will not grow
/// during the code under test.
fn warm(ctx: &egui::Context, labels: &[ExportLabel], scale: f32) {
    ctx.fonts_mut(|fonts| {
        for label in labels {
            fonts.layout_no_wrap(
                label.text.clone(),
                egui::FontId::proportional(12.0 * scale.max(0.1)),
                egui::Color32::from_rgba_unmultiplied(
                    label.text_color.0,
                    label.text_color.1,
                    label.text_color.2,
                    label.text_color.3,
                ),
            );
        }
    });
}
// Frozen original label loop. Corrected mode changes only the point at which
// each label's tessellator takes its atlas dimensions; it never batches layouts.
fn reference(
    canvas: &mut [u8],
    labels: &[ExportLabel],
    scale: f32,
    egui_ctx: &egui::Context,
    correct_dimensions: bool,
) -> (usize, usize) {
    let geometry = geometry();
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let mut work = (0, 0);
    let label_scale = scale.max(0.1);
    let font_size = 12.0 * label_scale;
    let corner_radius = 2.0 * label_scale;
    let padding = 2.0 * label_scale;
    let label_offset = 14.0 * label_scale;

    egui_ctx.fonts_mut(|fonts| {
        let started = Instant::now();
        let mut tessellator = egui::epaint::Tessellator::new(
            1.0,
            egui::epaint::TessellationOptions::default(),
            fonts.font_image_size(),
            Default::default(),
        );

        for label in labels {
            if label.text.is_empty() {
                continue;
            }
            let center = geometry.to_pixel(label.lon, label.lat);
            if center.0 < -200.0
                || center.0 > geometry.width as f32 + 200.0
                || center.1 < -200.0
                || center.1 > geometry.height as f32 + 200.0
            {
                continue;
            }

            let text_color = egui::Color32::from_rgba_unmultiplied(
                label.text_color.0,
                label.text_color.1,
                label.text_color.2,
                label.text_color.3,
            );
            let galley = fonts.layout_no_wrap(
                label.text.clone(),
                egui::FontId::proportional(font_size),
                text_color,
            );
            let galley_size = galley.size();
            let label_center_y = center.1 + label_offset;
            let text_min_x = center.0 - galley_size.x * 0.5;
            let text_min_y = label_center_y - galley_size.y * 0.5;
            let text_max_x = text_min_x + galley_size.x;
            let text_max_y = text_min_y + galley_size.y;

            // 1. Rounded background pill
            draw_rounded_rect(
                canvas,
                width,
                height,
                (
                    text_min_x - padding,
                    text_min_y - padding,
                    text_max_x + padding,
                    text_max_y + padding,
                ),
                corner_radius,
                label.bg_color,
            );

            // 2. Tessellate and draw text
            // Independent oracle: the same one-label-at-a-time rendering,
            // with UV normalization using the current atlas dimensions.
            if correct_dimensions {
                tessellator = egui::epaint::Tessellator::new(
                    1.0,
                    Default::default(),
                    fonts.font_image_size(),
                    Default::default(),
                );
            }
            let shape =
                egui::epaint::Shape::galley(egui::pos2(text_min_x, text_min_y), galley, text_color);
            let mut mesh = egui::epaint::Mesh::default();
            tessellator.tessellate_shape(shape, &mut mesh);

            let image = fonts.image();
            work.0 += 1;
            work.1 += image.pixels.len();
            draw_font_mesh(canvas, width, height, &mesh, &image);
        }
        LEGACY_LOCK_TIME.set(started.elapsed());
    });
    work
}
#[test]
fn qualifying_batch_clones_one_atlas() {
    let ctx = context();
    let labels: Vec<_> = (0..64)
        .map(|i| {
            label(
                format!("Site {i}"),
                30.0 + (i % 8) as f64 * 75.0,
                20.0 + (i / 8) as f64 * 50.0,
            )
        })
        .collect();
    warm(&ctx, &labels, 1.0);
    let mut expected = canvas();
    let old_work = reference(&mut expected, &labels, 1.0, &ctx, false);
    let mut actual = canvas();
    draw_site_labels(
        &mut actual,
        geometry(),
        &labels,
        1.0,
        &ctx,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(actual, expected);
    let events = events();
    let snapshots: Vec<_> = events
        .iter()
        .filter_map(|(event, _)| {
            if let Event::Snapshot(n) = event {
                Some(*n)
            } else {
                None
            }
        })
        .collect();
    println!(
        "atlas work: legacy clones={} pixels={}, actual clones={} pixels={}",
        old_work.0,
        old_work.1,
        snapshots.len(),
        snapshots.iter().sum::<usize>()
    );
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        events
            .iter()
            .filter(|(event, _)| *event == Event::Layout)
            .count(),
        labels.len()
    );
    assert_eq!(
        events
            .iter()
            .filter(|(event, _)| *event == Event::Raster)
            .count(),
        labels.len()
    );
    let entered = events
        .iter()
        .find(|(event, _)| *event == Event::LockEntered)
        .unwrap()
        .1;
    let released = events
        .iter()
        .find(|(event, _)| *event == Event::LockReleased)
        .unwrap()
        .1;
    println!(
        "64-label measured lock duration: legacy={:?}, batched={:?} (local debug fixture, not application timing)",
        LEGACY_LOCK_TIME.get(),
        released.duration_since(entered)
    );
}
#[test]
fn cold_growing_atlas_matches_current_dimension_oracle() {
    let labels: Vec<_> = (0..24)
        .map(|i| {
            let text: String = (0..12)
                .filter_map(|j| char::from_u32(0x30 + i * 12 + j))
                .collect();
            label(text, 320.0, 20.0 + (i % 4) as f64 * 100.0)
        })
        .collect();
    let baseline_ctx = context();
    let initial = baseline_ctx.fonts(|fonts| fonts.font_image_size());
    let mut baseline = canvas();
    let old_work = reference(&mut baseline, &labels, 8.0, &baseline_ctx, false);
    let final_size = baseline_ctx.fonts(|fonts| fonts.font_image_size());
    assert_ne!(initial, final_size, "fixture must grow atlas");
    let mut expected = canvas();
    reference(&mut expected, &labels, 8.0, &context(), true);
    let broken = baseline
        .iter()
        .zip(&expected)
        .filter(|(a, b)| a != b)
        .count();
    println!(
        "cold atlas growth: {initial:?} -> {final_size:?}; legacy/correct differing RGBA bytes={broken}"
    );
    assert!(broken > 0);
    events();
    let mut actual = canvas();
    draw_site_labels(
        &mut actual,
        geometry(),
        &labels,
        8.0,
        &context(),
        &Default::default(),
    )
    .unwrap();
    let mismatch = actual.iter().zip(&expected).filter(|(a, b)| a != b).count();
    assert_eq!(mismatch, 0, "batch must match correct dimension oracle");
    let snapshots: Vec<_> = events()
        .iter()
        .filter_map(|(event, _)| match event {
            Event::Snapshot(n) => Some(*n),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots, vec![final_size[0] * final_size[1]]);
    println!(
        "cold growing atlas work: legacy clones={} pixels={}, batched clones=1 pixels={}",
        old_work.0, old_work.1, snapshots[0]
    );
}

struct HookGuard;
impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOK.with_borrow_mut(|hook| *hook = None);
    }
}
fn hook(callback: impl FnMut(Event) + 'static) -> HookGuard {
    HOOK.with_borrow_mut(|hook| *hook = Some(Box::new(callback)));
    HookGuard
}
fn varied_labels() -> Vec<ExportLabel> {
    let mut labels = vec![
        label("Café Zürich", 290.25, 160.75),
        label("Αθήνα Ж", 302.5, 166.25),
        label("東京 🚀", 310.0, 170.0),
        label("", 320.0, 240.0),
        label("Off west", -201.0, 50.0),
        label("Off east", 841.0, 50.0),
        label("Off north", 50.0, -201.0),
        label("Off south", 50.0, 681.0),
        label("Near west", -199.0, 50.0),
        label("Near east", 839.0, 50.0),
        label("Near north", 50.0, -199.0),
        label("Near south", 50.0, 679.0),
        label("Transparent", 320.0, 320.0),
    ];
    labels[0].bg_color = (160, 20, 90, 74);
    labels[0].text_color = (80, 200, 255, 133);
    labels[1].bg_color = (30, 150, 90, 255);
    labels[1].text_color = (0, 0, 0, 255);
    labels[2].bg_color = (10, 80, 255, 0);
    labels[2].text_color = (255, 40, 90, 44);
    labels[12].bg_color.3 = 0;
    labels[12].text_color.3 = 0;
    labels
}
#[test]
fn exact_pixels_match_legacy_when_warm_and_correct_oracle_when_cold() {
    let labels = varied_labels();
    let mut cases = 0;
    for scale in [0.0, 0.1, 0.75, 1.0, 2.0, 4.0, 8.0, f32::NAN] {
        for prewarm in [false, true] {
            let ctx = context();
            let reference_ctx = context();
            if prewarm {
                warm(&ctx, &labels, scale);
                warm(&reference_ctx, &labels, scale);
            }
            let mut expected = canvas();
            reference(&mut expected, &labels, scale, &reference_ctx, !prewarm);
            let mut actual = canvas();
            draw_site_labels(
                &mut actual,
                geometry(),
                &labels,
                scale,
                &ctx,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(
                actual.iter().zip(&expected).filter(|(a, b)| a != b).count(),
                0,
                "scale={scale:?}, prewarm={prewarm}"
            );
            cases += 1;
        }
    }
    // Ensure the fixture really tests pill/text interleaving and source order.
    let mut ordered = canvas();
    reference(&mut ordered, &labels, 2.0, &context(), true);
    let mut reversed = canvas();
    let mut reverse_labels = labels;
    reverse_labels.reverse();
    reference(&mut reversed, &reverse_labels, 2.0, &context(), true);
    assert_ne!(ordered, reversed);
    println!(
        "exact label RGBA equivalence: {cases} cold/warm/scale/alpha/Unicode cases; reversed overlap differs"
    );
}
#[test]
fn empty_and_offscreen_batches_do_no_font_work() {
    for labels in [
        vec![],
        vec![label("", 320.0, 240.0)],
        vec![label("Skipped", 1000.0, 240.0)],
    ] {
        events();
        let mut actual = canvas();
        draw_site_labels(
            &mut actual,
            geometry(),
            &labels,
            1.0,
            &egui::Context::default(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(actual, canvas());
        assert!(events().iter().all(|(event, _)| *event == Event::Filter));
    }
}
#[test]
fn font_context_is_available_and_snapshot_stays_valid_during_raster() {
    let ctx = context();
    let labels = vec![
        label("North 01", 200.0, 150.0),
        label("South 02", 350.0, 150.0),
    ];
    let mut expected = canvas();
    reference(&mut expected, &labels, 1.0, &context(), true);
    let worker_ctx = ctx.clone();
    let mut accessed = false;
    let _guard = hook(move |event| {
        if event == Event::Raster && !accessed {
            accessed = true;
            let ctx = worker_ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let (before, after) = ctx.fonts_mut(|fonts| {
                    let before = fonts.font_image_size();
                    fonts.layout_no_wrap(
                        "WIDE NEW GLYPHS ÉΩЖ".into(),
                        egui::FontId::proportional(128.0),
                        egui::Color32::WHITE,
                    );
                    (before, fonts.font_image_size())
                });
                tx.send((before, after)).unwrap();
            });
            let (before, after) = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("live font context must be accessible while export is in raster phase");
            worker.join().unwrap();
            assert_ne!(
                before, after,
                "concurrent mutation must grow the live atlas"
            );
        }
    });
    let mut actual = canvas();
    events();
    draw_site_labels(
        &mut actual,
        geometry(),
        &labels,
        1.0,
        &ctx,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        actual, expected,
        "owned galleys and atlas must survive live atlas growth"
    );
    let trace = events();
    let enter = trace
        .iter()
        .position(|(e, _)| *e == Event::LockEntered)
        .unwrap();
    let release = trace
        .iter()
        .position(|(e, _)| *e == Event::LockReleased)
        .unwrap();
    let snapshot = trace
        .iter()
        .position(|(e, _)| matches!(e, Event::Snapshot(_)))
        .unwrap();
    assert!(enter < snapshot && snapshot < release);
    assert!(
        trace
            .iter()
            .enumerate()
            .filter(|(_, (e, _))| *e == Event::Layout)
            .all(|(i, _)| enter < i && i < snapshot)
    );
    assert!(
        trace
            .iter()
            .enumerate()
            .filter(|(_, (e, _))| matches!(e, Event::Raster | Event::PillRow | Event::TextRow))
            .all(|(i, _)| i > release)
    );
    println!(
        "measured label font-lock interval={:?}; every placement/raster event occurs after release; concurrent font write completed",
        trace[release].1.duration_since(trace[enter].1)
    );
}
#[test]
fn cancellation_stops_filter_layout_snapshot_and_raster_rows() {
    let labels = vec![
        label("First label", 220.0, 120.0),
        label("Second label", 300.0, 150.0),
    ];
    for stage in [
        Event::Filter,
        Event::Layout,
        Event::Snapshot(0),
        Event::Raster,
        Event::PillRow,
        Event::TextRow,
    ] {
        let control = crate::export_job::ExportControl::default();
        let cancel = control.clone();
        let _guard = hook(move |event| {
            if event == stage || matches!((event, stage), (Event::Snapshot(_), Event::Snapshot(_)))
            {
                cancel.cancel();
            }
        });
        events();
        let result = draw_site_labels(
            &mut canvas(),
            geometry(),
            &labels,
            2.0,
            &context(),
            &control,
        );
        assert_eq!(result.unwrap_err(), "Export canceled.");
        let trace = events();
        if stage == Event::Layout {
            assert_eq!(trace.iter().filter(|(e, _)| *e == Event::Layout).count(), 1);
            assert!(
                !trace
                    .iter()
                    .any(|(e, _)| matches!(e, Event::Snapshot(_) | Event::Raster))
            );
        }
        if matches!(stage, Event::PillRow | Event::TextRow) {
            assert_eq!(
                trace.iter().filter(|(e, _)| *e == stage).count(),
                1,
                "no following raster row after cancel"
            );
            assert_eq!(
                trace.iter().filter(|(e, _)| *e == Event::Raster).count(),
                1,
                "second label must not rasterize"
            );
        }
    }
    let control = crate::export_job::ExportControl::default();
    control.cancel();
    events();
    assert!(
        draw_site_labels(
            &mut canvas(),
            geometry(),
            &labels,
            1.0,
            &egui::Context::default(),
            &control
        )
        .is_err()
    );
    assert!(events().is_empty());
}
fn export_request(path: PathBuf, labels: Vec<ExportLabel>, scale: f32) -> ExportRequest {
    ExportRequest {
        path: Some(path),
        geometry: geometry(),
        base_map: BaseMap::None,
        map_layers: MapLayers::default(),
        hexes: Arc::new(vec![]),
        stats_hexes: Arc::new(vec![]),
        legend_signal_bands: None,
        legend_population: None,
        markers: vec![],
        links: vec![],
        labels,
        scale,
        offline: true,
        legend: None,
        stats: None,
        copy_to_clipboard: false,
        control: Default::default(),
    }
}

#[test]
fn exported_site_text_stays_in_front_of_an_unavoidable_leader_crossing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("label-crossing.png");
    let mut site_label = label("SITE AT CALLOUT ANCHOR", 320.0, 226.0);
    site_label.bg_color.3 = 255;
    let mut request = export_request(path.clone(), vec![site_label], 1.0);
    let (tx, _rx) = std::sync::mpsc::channel();
    let ctx = context();
    render_blocking(&request, &tx, &ctx).unwrap();
    let reference = image::open(&path).unwrap().into_rgba8();
    let (lon, lat) = geometry().to_lon_lat(320.0, 240.0);
    request.legend = Some(LegendRequest {
        entries: vec![LegendEntry {
            lon,
            lat,
            lines: vec!["Callout card".into()],
        }],
        style: LegendStyle::Callout,
        summary: None,
    });
    let summary = render_blocking(&request, &tx, &ctx).unwrap();
    assert_eq!(summary.legend.drawn, 1);
    let actual = image::open(&path).unwrap().into_rgba8();
    assert_ne!(actual, reference);
    for y in 237..244 {
        for x in 300..341 {
            assert_eq!(
                actual.get_pixel(x, y),
                reference.get_pixel(x, y),
                "label pixel {x}, {y}"
            );
        }
    }
}

#[test]
fn png_export_preserves_exact_label_pixels_and_cancellation_keeps_destination() {
    let directory = tempfile::tempdir().unwrap();
    for scale in [1.0, 8.0] {
        let path = directory.path().join(format!("labels-{scale}.png"));
        let labels = varied_labels();
        let mut expected = canvas();
        reference(&mut expected, &labels, scale, &context(), true);
        let request = export_request(path.clone(), labels, scale);
        let (tx, _rx) = std::sync::mpsc::channel();
        let summary = render_blocking(&request, &tx, &context()).unwrap();
        assert_eq!((summary.width, summary.height), (640, 480));
        assert_eq!((summary.tiles_requested, summary.tiles_missing), (0, 0));
        assert_eq!(
            image::open(&path).unwrap().into_rgba8().into_raw(),
            expected
        );
    }
    let path = directory.path().join("canceled.png");
    std::fs::write(&path, b"previous image").unwrap();
    let request = export_request(path.clone(), varied_labels(), 1.0);
    let cancel = request.control.clone();
    let _guard = hook(move |event| {
        if event == Event::Layout {
            cancel.cancel();
        }
    });
    let (tx, _rx) = std::sync::mpsc::channel();
    assert_eq!(
        render_blocking(&request, &tx, &context()).err().unwrap(),
        "Export canceled."
    );
    assert_eq!(std::fs::read(path).unwrap(), b"previous image");
}
