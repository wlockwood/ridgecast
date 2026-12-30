//! Differential tests keep shader arithmetic error separate from model error.
use super::*;
use crate::engine::{itm_dsm, landcover::LandCoverConfig, propagation, site_fast};

fn stats(label: &str, errors: &mut [f64]) -> (f64, f64) {
    errors.sort_by(f64::total_cmp);
    let (max, p95) = (
        errors[errors.len() - 1],
        errors[(errors.len() * 95).div_ceil(100) - 1],
    );
    eprintln!(
        "Parity {label}: {} samples max {max:.6} p95 {p95:.6} dB",
        errors.len()
    );
    (max, p95)
}

#[test]
fn fused_preview_differential() {
    let _guard = hardware_test_guard();
    let Some(gpu) = GpuEngine::new() else {
        eprintln!("GPU adapter unavailable");
        return;
    };
    const N: usize = 61;
    let params = ProfileParams {
        freq_mhz: 915.,
        tx_height_m: 10.,
        rx_height_m: 2.,
        points_per_profile: N as u32,
        num_profiles: 1,
        step_m: 0.,
        _padding: [0; 2],
    };
    let config = LandCoverConfig {
        enabled: true,
        ..Default::default()
    };
    let settings = propagation::PropagationSettings::default();
    for name in [
        "flat",
        "single ridge",
        "multiple ridges",
        "clutter",
        "directional",
    ] {
        let mut ground = vec![100.; N];
        if name.contains("ridge") {
            ground[17] += 48.;
        }
        if name == "multiple ridges" {
            ground[31] += 69.;
            ground[48] += 45.;
        }
        let height = if name == "clutter" { 20. } else { 0. };
        let clutter = vec![height; N];
        let classes = [42u8; N];
        let step = 60.;
        let mut ray = vec![step as f32, N as f32];
        ray.extend(ground.iter().map(|&z| z as f32));
        ray.extend([0.; N]);
        let mut surface: Vec<f32> = ground.iter().map(|&z| (z + height) as f32).collect();
        let rate = config.clutter_attenuation_rate(42);
        surface.extend([rate as f32; N]);
        let pattern=crate::graph::antenna_pattern::parse_pattern_csv(b"cut,angle_deg,relative_gain_db\nazimuth,0,0\nazimuth,90,-20\nazimuth,180,-27\nazimuth,270,-20\nelevation,-10,-12\nelevation,0,0\nelevation,10,-6","test",&std::sync::atomic::AtomicBool::new(false)).unwrap();
        let directional = name == "directional";
        let patterns = [directional.then_some(&pattern), None];
        let queries: Vec<[f32; 4]> = (1..N)
            .map(|i| {
                if directional {
                    [6. * i as f32 % 360., i as f32 * 0.5 - 15., 0., 0.]
                } else {
                    [0.; 4]
                }
            })
            .collect();
        let (loss, gain) = gpu
            .preview(params, &ray, &surface, patterns, &queries)
            .unwrap();
        let fast = site_fast::calculate_radial(params, &ray, None).unwrap();
        let mut errors = vec![];
        let mut full_errors = vec![];
        let mut refined_errors = vec![];
        let mut radio = crate::graph::models::NodeProfile::default().resolve(None);
        radio.antenna_pattern = directional.then(|| Arc::new(pattern.clone()));
        for i in 1..N {
            let q = queries[i - 1];
            let expected_gain = if directional {
                radio.pattern_offset_for_ray_db(q[0] as f64, q[1] as f64)
            } else {
                0.
            };
            let bare = fast[i - 1] as f64;
            let through = itm_dsm::foliage_loss_db(
                &ground[..=i],
                &clutter[..=i],
                &classes[..=i],
                itm_dsm::CanopyDensity::UNMEASURED,
                10.,
                2.,
                step,
                &config,
            );
            let expected = if through > 0. {
                let mut over = ray.clone();
                for z in &mut over[2..2 + N] {
                    *z += height as f32;
                }
                let elevated = ProfileParams {
                    tx_height_m: 1.,
                    rx_height_m: 1.,
                    ..params
                };
                let top = site_fast::calculate_radial(elevated, &over, None).unwrap()[i - 1] as f64;
                let escape = |depth: f64| 18. * (1. - (-rate * depth / 18.).exp());
                let over_loss = top + escape(10.) + escape(18.);
                let power = |loss: f64| 10_f64.powf(-loss / 10.);
                bare.max(-10. * (power(bare + through) + power(over_loss)).log10())
            } else {
                bare
            };
            let actual = f64::from(loss[i - 1]) - f64::from(gain[i - 1]);
            errors.push((actual - expected + expected_gain).abs());
            let full = propagation::calculate_path_loss_with_settings(
                &settings,
                915.,
                10.,
                2.,
                step,
                &ground[..=i],
            )
            .path_loss_db;
            let extra = itm_dsm::clutter_excess_db_with_settings(
                &settings,
                full,
                &ground[..=i],
                &clutter[..=i],
                &classes[..=i],
                itm_dsm::CanopyDensity::UNMEASURED,
                10.,
                2.,
                step,
                915.,
                &config,
            );
            full_errors.push((actual - full - extra + expected_gain).abs());
            let refined = if refine_ridge(&ground[..=i], step, 915., 10., 2.) {
                full + extra - f64::from(gain[i - 1])
            } else {
                actual
            };
            refined_errors.push((refined - full - extra + expected_gain).abs());
        }
        let (max, p95) = stats(name, &mut errors);
        assert!(max < 0.05 && p95 < 0.01);
        let (model_max, model_p95) = stats(&format!("{name} vs full CPU"), &mut full_errors);
        assert!(model_max < 38. && model_p95 < 25.);
        let (max, p95) = stats(&format!("{name} refined vs full CPU"), &mut refined_errors);
        assert!(max < 1. && p95 < 0.7);
        if directional && std::env::var_os("RIDGECAST_BENCH").is_some() {
            let rays = ray.repeat(256);
            let canopy = Vec::new();
            let angles = queries.repeat(256);
            let median = |run: &dyn Fn()| {
                run();
                let mut ms = vec![];
                for _ in 0..9 {
                    let now = std::time::Instant::now();
                    run();
                    ms.push(now.elapsed().as_secs_f64() * 1000.);
                }
                ms.sort_by(f64::total_cmp);
                ms[4]
            };
            let old = median(&|| {
                std::hint::black_box(gpu.try_calculate_propagation_radial(params, &rays).unwrap());
                std::hint::black_box(gpu.pattern_offsets(patterns, &angles).unwrap());
            });
            let new = median(&|| {
                std::hint::black_box(
                    gpu.preview(params, &rays, &canopy, patterns, &angles)
                        .unwrap(),
                );
            });
            let cpu = median(&|| {
                std::hint::black_box(site_fast::calculate_radial(params, &rays, None).unwrap());
                for q in &angles {
                    std::hint::black_box(radio.pattern_offset_for_ray_db(q[0] as f64, q[1] as f64));
                }
            });
            eprintln!("Fused 15360 rings: old {old:.3} ms new {new:.3} ms CPU {cpu:.3} ms");
        }
    }
}
