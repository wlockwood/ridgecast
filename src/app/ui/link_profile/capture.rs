//! Opt-in software captures of the real egui presentation, with synthetic path fixtures.
use super::*;
use crate::app::{test_frame::RunTestFrame, units::UnitSystem};

#[test]
#[ignore = "writes native egui fixture images; set RIDGECAST_PROFILE_CAPTURE_DIR"]
fn capture_link_profile_hierarchy() {
    let destination = std::path::PathBuf::from(
        std::env::var_os("RIDGECAST_PROFILE_CAPTURE_DIR").expect("capture destination"),
    );
    std::fs::create_dir_all(&destination).unwrap();
    let (_scratch, snapshot) = tests::fixture();
    let mut snapshot = std::sync::Arc::try_unwrap(snapshot).ok().unwrap();
    snapshot.input.source.name = "Phinney Hub".into();
    snapshot.input.target.name = "Crown Hill Relay".into();
    snapshot.geometry.endpoints[0].node.name = "Phinney Hub".into();
    snapshot.geometry.endpoints[1].node.name = "Crown Hill Relay".into();
    let evaluation = std::sync::Arc::get_mut(&mut snapshot.evaluation).unwrap();
    let last = evaluation.profile.len() - 1;
    for i in 0..=last {
        let x = i as f64 / last as f64;
        let ground = 100. - 35. * (std::f64::consts::PI * x).sin().powi(2);
        evaluation.profile[i] = ground;
        evaluation.terrain_profile[i] = ground;
        evaluation.clutter_profile[i] = if i == 0 || i == last {
            0.
        } else if (0.78..0.85).contains(&x) {
            35.
        } else {
            8.
        };
        evaluation.landcover_classes[i] = if x < 0.33 {
            41
        } else if x < 0.66 {
            21
        } else {
            11
        };
    }
    evaluation.surface_status.enabled = true;
    evaluation.surface_status.total_probes = evaluation.profile.len();
    evaluation.surface_status.policy_usable_probes = evaluation.profile.len() / 4;
    snapshot.surface_classes = vec![41, 21, 11];
    for (name, size, scale, open, colors, unknown) in [
        ("clear", egui::vec2(1100., 800.), 1., false, false, false),
        (
            "wide-collapsed",
            egui::vec2(1100., 800.),
            1.,
            false,
            false,
            false,
        ),
        (
            "wide-expanded",
            egui::vec2(1100., 800.),
            1.,
            true,
            false,
            false,
        ),
        (
            "class-colors",
            egui::vec2(1100., 800.),
            1.,
            true,
            true,
            false,
        ),
        ("narrow", egui::vec2(700., 900.), 1., true, false, false),
        ("short", egui::vec2(600., 400.), 1., true, false, false),
        (
            "high-dpi-unknown",
            egui::vec2(1100., 800.),
            2.,
            false,
            false,
            true,
        ),
    ] {
        let mounting = if name == "clear" { 50. } else { 10. };
        snapshot.input.source.antenna_height_agl = mounting;
        snapshot.input.target.antenna_height_agl = mounting;
        snapshot.geometry = crate::link_profile::analyze_profile(
            crate::link_profile::ProfileDiagnosticsRequest {
                evaluation: &snapshot.evaluation,
                endpoints: &[snapshot.input.source.clone(), snapshot.input.target.clone()],
                configured_heights_m: [mounting; 2],
            },
            &|| false,
        )
        .unwrap();
        if unknown {
            snapshot.budgets = [
                Err("Receiver reference unavailable".into()),
                Err("Receiver reference unavailable".into()),
            ];
            snapshot.geometry.direct_ray_clear = None;
            snapshot.geometry.minimum_clearance_ratio = None;
        }
        let ctx = egui::Context::default();
        crate::app::ui::fonts::install(&ctx);
        ctx.set_pixels_per_point(scale);
        let mut state = ProfileUiState {
            legend_open: open,
            landcover_colors: colors,
            ..Default::default()
        };
        let mut solve = Default::default();
        let mut output = None;
        for _ in 0..6 {
            output = Some(ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ui| {
                    ui.heading("Link Profile");
                    window::show_toolbar(ui, true, false, false);
                    window::render_scrollable(
                        ui,
                        &snapshot,
                        &mut state,
                        &mut solve,
                        None,
                        window::ProfileAccess::Editable,
                        UnitSystem::UsCustomary,
                    );
                },
            ));
        }
        let output = output.unwrap();
        let image = rasterize(&ctx, output.shapes, size, scale);
        image.save(destination.join(format!("{name}.png"))).unwrap();
    }
}

fn rasterize(
    ctx: &egui::Context,
    shapes: Vec<egui::epaint::ClippedShape>,
    size: egui::Vec2,
    scale: f32,
) -> image::RgbaImage {
    let atlas = ctx.fonts(|fonts| fonts.image());
    let mut canvas = image::RgbaImage::from_pixel(
        (size.x * scale) as u32,
        (size.y * scale) as u32,
        image::Rgba([27, 27, 27, 255]),
    );
    for primitive in ctx.tessellate(shapes, scale) {
        let egui::epaint::Primitive::Mesh(mesh) = primitive.primitive else {
            continue;
        };
        assert_eq!(mesh.texture_id, egui::TextureId::default());
        for indices in mesh.indices.as_chunks::<3>().0 {
            let vertices: [_; 3] = std::array::from_fn(|i| mesh.vertices[indices[i] as usize]);
            let positions = vertices.map(|v| v.pos.to_vec2() * scale);
            let clip_min = primitive.clip_rect.min.to_vec2() * scale;
            let clip_max = primitive.clip_rect.max.to_vec2() * scale;
            let min_x = positions
                .iter()
                .map(|p| p.x)
                .fold(f32::INFINITY, f32::min)
                .max(clip_min.x)
                .max(0.)
                .floor() as u32;
            let min_y = positions
                .iter()
                .map(|p| p.y)
                .fold(f32::INFINITY, f32::min)
                .max(clip_min.y)
                .max(0.)
                .floor() as u32;
            let max_x = positions
                .iter()
                .map(|p| p.x)
                .fold(f32::NEG_INFINITY, f32::max)
                .min(clip_max.x)
                .min(canvas.width() as f32)
                .ceil()
                .max(0.) as u32;
            let max_y = positions
                .iter()
                .map(|p| p.y)
                .fold(f32::NEG_INFINITY, f32::max)
                .min(clip_max.y)
                .min(canvas.height() as f32)
                .ceil()
                .max(0.) as u32;
            let edge = |a: egui::Vec2, b: egui::Vec2, p: egui::Vec2| {
                (p.x - a.x) * (b.y - a.y) - (p.y - a.y) * (b.x - a.x)
            };
            let area = edge(positions[0], positions[1], positions[2]);
            if area.abs() < 0.0001 {
                continue;
            }
            for y in min_y..max_y {
                for x in min_x..max_x {
                    let p = egui::vec2(x as f32 + 0.5, y as f32 + 0.5);
                    let weights = [
                        edge(positions[1], positions[2], p) / area,
                        edge(positions[2], positions[0], p) / area,
                        edge(positions[0], positions[1], p) / area,
                    ];
                    if weights.iter().any(|w| *w < 0.) {
                        continue;
                    }
                    let uv = vertices
                        .iter()
                        .zip(weights)
                        .fold(egui::Vec2::ZERO, |uv, (v, w)| uv + v.uv.to_vec2() * w);
                    let tx =
                        (uv.x * atlas.size[0] as f32).clamp(0., atlas.size[0] as f32 - 1.) as usize;
                    let ty =
                        (uv.y * atlas.size[1] as f32).clamp(0., atlas.size[1] as f32 - 1.) as usize;
                    let texture = atlas.pixels[ty * atlas.size[0] + tx].to_array();
                    let color: [f32; 4] = std::array::from_fn(|c| {
                        vertices
                            .iter()
                            .zip(weights)
                            .map(|(v, w)| f32::from(v.color.to_array()[c]) * w)
                            .sum::<f32>()
                            / 255.
                            * f32::from(texture[c])
                            / 255.
                    });
                    let pixel = canvas.get_pixel_mut(x, y);
                    for c in 0..3 {
                        pixel[c] = ((color[c] + f32::from(pixel[c]) / 255. * (1. - color[3]))
                            * 255.)
                            .clamp(0., 255.) as u8;
                    }
                }
            }
        }
    }
    canvas
}
