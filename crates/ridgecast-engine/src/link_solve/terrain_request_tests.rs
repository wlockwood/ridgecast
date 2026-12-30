use super::*;
use crate::engine::terrain::{ElevationSource, GeoPoint, TerrainManagerConfig};

#[test]
fn prepared_link_profiles_preserve_fallback_values_and_mark_them_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(dir.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            fallback_elevation_m: 42.0,
            ..Default::default()
        },
    );
    let path = [
        GeoPoint { lat: 0.0, lon: 0.0 },
        GeoPoint {
            lat: 0.0,
            lon: 0.01,
        },
    ];
    let (samples, complete) = prepared_link_profile(&manager, path, 3, &AtomicBool::new(false));
    assert!(!complete);
    assert_eq!(samples.len(), 3);
    assert!(
        samples
            .iter()
            .all(|s| s.elevation_m == 42.0 && s.source == ElevationSource::Fallback)
    );
    let (canceled, _) = prepared_link_profile(&manager, path, 3, &AtomicBool::new(true));
    assert!(canceled.is_empty());
}
