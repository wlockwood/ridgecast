//! Conservative arithmetic for the optional global modeled-obstruction estimate.

use super::{ElevationSample, ElevationSource};

/// Only a real GEDTM ground sample can be paired with an observed GLO surface.
/// Implausibly large differences are unknown, not a trustworthy obstacle.
pub(super) fn estimated_height(
    ground: ElevationSample,
    surface: Option<f64>,
    surface_offset_m: f64,
) -> Option<f64> {
    if ground.source != ElevationSource::Gedtm30
        || !ground.elevation_m.is_finite()
        || !surface_offset_m.is_finite()
    {
        return None;
    }
    let difference = surface? + surface_offset_m - ground.elevation_m;
    if !difference.is_finite() || !(-150.0..=150.0).contains(&difference) {
        return None;
    }
    Some(difference.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::estimated_height;
    use crate::engine::terrain::{ElevationSample, ElevationSource};

    #[test]
    fn estimate_requires_ground_provenance_and_preserves_missing_and_zero() {
        let ground = ElevationSample {
            elevation_m: 100.0,
            source: ElevationSource::Gedtm30,
        };
        assert_eq!(estimated_height(ground, Some(112.0), 3.0), Some(15.0));
        assert_eq!(estimated_height(ground, Some(99.0), 0.0), Some(0.0));
        assert_eq!(estimated_height(ground, None, 0.0), None);
        assert_eq!(estimated_height(ground, Some(f64::NAN), 0.0), None);
        assert_eq!(estimated_height(ground, Some(300.0), 0.0), None);
        assert_eq!(estimated_height(ground, Some(-100.0), 0.0), None);
        assert_eq!(
            estimated_height(
                ElevationSample {
                    source: ElevationSource::Glo30,
                    ..ground
                },
                Some(112.0),
                0.0
            ),
            None
        );
    }

    #[test]
    fn canceled_link_preparation_leaves_paused_download_promptly() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        crate::engine::download_tracker::set_offline(false);
        crate::engine::download_tracker::pause_all();
        let root = tempfile::tempdir().unwrap();
        let terrain = crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(root.path().to_owned()),
            crate::engine::terrain::TerrainManagerConfig {
                enable_gedtm30: true,
                enable_glo30: true,
                ..Default::default()
            },
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let sample = ElevationSample {
                elevation_m: 100.0,
                source: ElevationSource::Gedtm30,
            };
            terrain.prepare_coarse_obstruction_profile(
                &[sample],
                (35.75, 139.25),
                (35.75, 139.25),
                &|| !worker_cancel.load(Ordering::Relaxed),
            );
            sender.send(()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(150));
        cancel.store(true, Ordering::Relaxed);
        let stopped = receiver.recv_timeout(Duration::from_secs(3)).is_ok();
        crate::engine::download_tracker::resume_all();
        worker.join().unwrap();
        assert!(
            stopped,
            "local cancellation must interrupt a paused auxiliary fetch"
        );
    }
}
