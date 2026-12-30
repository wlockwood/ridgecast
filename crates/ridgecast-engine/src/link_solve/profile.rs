//! Terrain profile preparation for link paths.

use crate::engine::terrain::TerrainManager;
use std::sync::atomic::{AtomicBool, Ordering};

/// Prepare a whole sampled path in bounded groups. A request failure retains
/// legacy source fallback for the solver but prevents persisting an incomplete run.
#[cfg(test)]
pub(super) fn prepared_link_profile(
    terrain: &TerrainManager,
    path: [crate::engine::terrain::GeoPoint; 2],
    count: usize,
    cancel: &AtomicBool,
) -> (Vec<crate::engine::terrain::ElevationSample>, bool) {
    prepared_link_profile_with_session(terrain, &mut None, path, count, cancel)
}

pub(super) fn prepared_link_profile_with_session(
    terrain: &TerrainManager,
    session: &mut Option<crate::engine::terrain::TerrainBatchRequest>,
    path: [crate::engine::terrain::GeoPoint; 2],
    count: usize,
    cancel: &AtomicBool,
) -> (Vec<crate::engine::terrain::ElevationSample>, bool) {
    use crate::engine::terrain::{
        ElevationSample, ProfileSampling, TerrainReadError, TerrainSampleStatus,
    };
    let active = || !cancel.load(Ordering::Relaxed);
    let sampled = match session {
        Some(session) => session.sample_profile(&path, ProfileSampling::Count(count), &active),
        None => terrain.sample_profile(&path, ProfileSampling::Count(count), &active),
    };
    match sampled {
        Ok(profile) => {
            let complete = profile
                .iter()
                .all(|p| p.sample.status == TerrainSampleStatus::Ready);
            (
                profile
                    .into_iter()
                    .map(|p| ElevationSample {
                        elevation_m: p.sample.elevation_m.unwrap_or(f64::NAN),
                        source: p.sample.source,
                    })
                    .collect(),
                complete,
            )
        }
        Err(TerrainReadError::Canceled) => (Vec::new(), false),
        Err(_) => {
            if cancel.load(Ordering::Relaxed) {
                return (Vec::new(), false);
            }
            (
                terrain.generate_profile_samples(
                    path[0].lat,
                    path[0].lon,
                    path[1].lat,
                    path[1].lon,
                    count,
                    None,
                    0,
                ),
                false,
            )
        }
    }
}
