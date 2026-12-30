use super::*;
use crate::engine::terrain::{ElevationSample, ElevationSource};

#[test]
fn offline_missing_terrain_is_unavailable_but_a_real_weak_signal_is_not() {
    let samples = vec![
        ElevationSample {
            elevation_m: 100.0,
            source: ElevationSource::Glo30,
        },
        ElevationSample {
            elevation_m: 100.0,
            source: ElevationSource::Fallback,
        },
    ];
    assert!(coverage_profile_from_samples(samples).is_none());
    assert_ne!(-20.0_f32, COVERAGE_UNAVAILABLE_OFFLINE);
}

#[test]
fn empty_non_offline_ray_is_not_labeled_as_missing_offline_terrain() {
    let (profile, missing_offline) = coverage_ray_from_samples(Vec::new());
    assert!(profile.is_empty());
    assert!(!missing_offline);

    let samples = vec![ElevationSample {
        elevation_m: 100.0,
        source: ElevationSource::Fallback,
    }];
    let (profile, missing_offline) = coverage_ray_from_samples(samples);
    assert!(profile.is_empty());
    assert!(missing_offline);
}

#[test]
fn radial_missing_terrain_preserves_the_valid_prefix() {
    let samples = vec![
        ElevationSample {
            elevation_m: 120.0,
            source: ElevationSource::Glo30,
        },
        ElevationSample {
            elevation_m: 125.0,
            source: ElevationSource::Glo30,
        },
        ElevationSample {
            elevation_m: 100.0,
            source: ElevationSource::Fallback,
        },
        ElevationSample {
            elevation_m: 130.0,
            source: ElevationSource::Glo30,
        },
    ];
    let (prefix, missing) = coverage_ray_from_samples(samples);
    assert!(missing);
    assert_eq!(prefix, vec![120.0, 125.0]);
}
