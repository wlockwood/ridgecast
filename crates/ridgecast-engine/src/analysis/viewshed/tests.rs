use super::*;

fn plain() -> Rays {
    let mut options = Options::at(GeoPoint {
        lat: 0.,
        lon: 179.9999,
    });
    options.radius_cells = 16;
    options.radius_m = 1600.;
    options.k = None;
    let grid = Grid::new(options).unwrap();
    Rays::new(
        options,
        grid,
        vec![
            Some(Surface {
                ground: 40.,
                extra: 0.
            });
            grid.side * grid.side
        ],
    )
    .unwrap()
}

#[test]
fn ridge_blocks_only_targets_behind_it_and_sets_the_eastern_horizon() {
    let mut rays = plain();
    let mid = rays.surface.len() / 2;
    rays.surface[mid + 3].as_mut().unwrap().extra = 40.;
    let result = rays
        .run(&AtomicBool::new(false), Evidence::default())
        .unwrap();
    assert_eq!(result.cells[mid + 3], Visibility::Visible);
    assert_eq!(result.cells[mid + 6], Visibility::Hidden);
    assert_eq!(result.cells[mid - 6], Visibility::Visible);
    assert_eq!(result.cells[0], Visibility::Outside);
    assert!((result.horizon_deg[180].unwrap() - 0.1_f64.atan().to_degrees()).abs() < 1e-10);
    assert!(result.horizon_deg[0].unwrap() < 0.);
    let east = rays.grid.point(22, 16);
    assert!(east.lon < -179.);
    assert!(rays.label(east, true, |_| Some(1.5)).is_none());
    let label = rays.label(east, false, |_| Some(90.)).unwrap();
    assert_eq!(label.bearing_deg, 90.);
    assert!((label.distance_m - 600.).abs() < 1e-5);
}

#[test]
fn missing_samples_break_panorama_and_visibility_without_assuming_sea_level() {
    let mut rays = plain();
    let mid = rays.surface.len() / 2;
    rays.surface[mid - 1] = None;
    let result = rays
        .run(&AtomicBool::new(false), Evidence::default())
        .unwrap();
    assert_eq!(result.cells[mid - 1], Visibility::Unknown);
    assert_eq!(result.cells[mid - 15], Visibility::Unknown);
    assert_eq!(result.horizon_deg[540], None);
    assert!(result.horizon_deg[180].is_some());
    rays.surface[mid] = None;
    assert!(Rays::new(rays.options, rays.grid, rays.surface).is_err());
}

#[test]
fn curvature_and_k_change_the_horizon_and_los() {
    let mut options = plain().options;
    options.observer_m = 2.;
    options.target_m = 2.;
    options.radius_m = 11_000.;
    let index = 33 * 16 + 32;
    let run = |k| {
        let options = Options { k, ..options };
        let rays = Rays::new(options, Grid::new(options).unwrap(), plain().surface).unwrap();
        rays.run(&AtomicBool::new(false), Evidence::default())
            .unwrap()
    };
    let curved = run(Some(1.));
    let refracted = run(Some(4. / 3.));
    assert_eq!(curved.cells[index], Visibility::Hidden);
    assert_eq!(refracted.cells[index], Visibility::Visible);
    assert_eq!(run(None).cells[index], Visibility::Visible);
    assert!(curved.horizon_deg[180] < refracted.horizon_deg[180]);
}

#[test]
fn invalid_grids_reject_unbounded_and_nonfinite_inputs_before_sampling() {
    let o = plain().options;
    for value in [
        Options {
            radius_cells: usize::MAX,
            ..o
        },
        Options { k: Some(0.), ..o },
        Options {
            observer_m: f64::INFINITY,
            ..o
        },
        Options {
            target_m: f64::NAN,
            ..o
        },
        Options { radius_m: -1., ..o },
    ] {
        assert!(Grid::new(value).is_err());
    }
    assert!(
        plain()
            .run(&AtomicBool::new(true), Evidence::default())
            .is_err()
    );
}

#[test]
fn geotiff_classes_and_png_colors_round_trip_and_cancel_preserves_existing_file() {
    use tiff::{
        decoder::{Decoder, DecodingResult},
        tags::Tag,
    };
    let cancel = AtomicBool::new(false);
    let result = plain().run(&cancel, Evidence::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("result.tif");
    result.export(&tif, Format::GeoTiff, &cancel).unwrap();
    let mut tiff = Decoder::new(std::fs::File::open(&tif).unwrap()).unwrap();
    assert_eq!(tiff.dimensions().unwrap(), (33, 33));
    let tie = tiff.get_tag_f64_vec(Tag::ModelTiepointTag).unwrap();
    assert_eq!((tie[3], tie[4]), (result.grid.west, result.grid.north));
    assert!(
        tiff.get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
            .unwrap()
            .contains(&4326)
    );
    let DecodingResult::U8(classes) = tiff.read_image().unwrap() else {
        panic!("expected byte classes")
    };
    assert_eq!(classes[0], 0);
    assert_eq!(classes[16 * 33 + 16], 3);
    let png = dir.path().join("result.png");
    result.export(&png, Format::Png, &cancel).unwrap();
    let before = std::fs::read(&png).unwrap();
    let image = image::load_from_memory(&before).unwrap().into_rgba8();
    assert_eq!(image.get_pixel(16, 16).0, Visibility::Visible.rgba());
    cancel.store(true, Ordering::Relaxed);
    assert!(result.export(&png, Format::GeoTiff, &cancel).is_err());
    assert_eq!(std::fs::read(&png).unwrap(), before);
}

#[test]
fn planning_bench_viewshed() {
    let mut options = plain().options;
    options.radius_cells = 128;
    options.k = Some(4. / 3.);
    let grid = Grid::new(options).unwrap();
    let surface = (0..grid.side * grid.side)
        .map(|i| {
            Some(Surface {
                ground: 40. + (i % 13) as f64,
                extra: (i % 7) as f64,
            })
        })
        .collect();
    let rays = Rays::new(options, grid, surface).unwrap();
    let cancel = AtomicBool::new(false);
    let result = crate::performance::planning_probe("viewshed", 1, || {
        rays.run(&cancel, Evidence::default()).unwrap()
    });
    assert_eq!(result.cells.len(), 257 * 257);
    assert!(result.horizon_deg.iter().all(Option::is_some));
}

#[test]
fn parallel_grid_matches_serial_rays_even_across_holes() {
    let mut rays = plain();
    for (i, x) in rays.surface.iter_mut().enumerate() {
        if i % 23 == 0 {
            *x = None
        } else if i % 7 == 0 {
            x.as_mut().unwrap().extra = 8.
        }
    }
    let grid = rays
        .run(&AtomicBool::new(false), Evidence::default())
        .unwrap();
    for (i, &actual) in grid.cells.iter().enumerate() {
        let x = (i % grid.grid.side) as f64 - 16.;
        let y = (i / grid.grid.side) as f64 - 16.;
        assert_eq!(
            actual,
            rays.visibility(x, y, rays.surface[i], rays.options.target_m)
        );
    }
}

#[test]
fn viewshed_gpu_matches_holes_clutter_curvature_and_grazing_or_falls_back() {
    let _guard = crate::engine::gpu::hardware_test_guard();
    let cancel = AtomicBool::new(false);
    let mut options = Options::at(GeoPoint {
        lat: 47.,
        lon: -122.,
    });
    options.radius_cells = 128;
    let grid = Grid::new(options).unwrap();
    let surface = (0..grid.side * grid.side)
        .map(|i| {
            let (x, y) = (i % grid.side, i / grid.side);
            (x != 21 || y != 120).then_some(Surface {
                ground: 300. + (x as f64 / 18.).sin() * 15.,
                extra: if x == 61 || y == 190 { 35. } else { 0. },
            })
        })
        .collect();
    let rays = Rays::new(options, grid, surface).unwrap();
    let cpu = || rays.run(&cancel, Default::default()).unwrap();
    let reference = cpu();
    let unavailable =
        crate::engine::site_fast::try_backend(|| None::<crate::engine::gpu::GpuEngine>);
    assert_eq!(
        rays.run_accelerated(&cancel, Default::default(), unavailable.as_ref())
            .unwrap()
            .cells,
        reference.cells
    );
    let Some(gpu) = crate::engine::gpu::GpuEngine::new() else {
        return;
    };
    let device = || rays.gpu_cells(&gpu, &cancel).unwrap();
    let out = device();
    assert_eq!(
        out.iter()
            .zip(&reference.cells)
            .filter(|(a, b)| a != b)
            .count(),
        0
    );
    if std::env::var_os("RIDGECAST_BENCH").is_some() {
        let median = |run: &dyn Fn()| {
            let mut times = Vec::new();
            for _ in 0..9 {
                let now = std::time::Instant::now();
                run();
                times.push(now.elapsed().as_secs_f64() * 1000.);
            }
            times.sort_by(f64::total_cmp);
            times[4]
        };
        let a = median(&|| {
            std::hint::black_box(cpu());
        });
        let b = median(&|| {
            std::hint::black_box(
                rays.run_accelerated(&cancel, Default::default(), Some(&gpu))
                    .unwrap(),
            );
        });
        eprintln!(
            "Viewshed {}: CPU {a:.3} ms GPU {b:.3} ms ({:.2}x) {} cells",
            gpu.identity(),
            a / b,
            out.len()
        );
    }
}
