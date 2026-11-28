//! Approximate network candidate screening; never changes propagation heights.

use crate::engine::landcover::{LandCoverClass, LandCoverConfig, LandCoverManager};
use crate::engine::propagation::{PropagationModel, PropagationSettings};
use crate::engine::terrain::{ElevationSample, ElevationSource, TerrainManager};
use crate::graph::models::{HeightReference, NodeId, ResolvedNodeProfile};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Additional height above the antenna's actual mounting position, not an AGL floor.
const ANTENNA_BOOST_M: f64 = 50.0;
const EFFECTIVE_EARTH_RADIUS_M: f64 = 6_371_000.0 * (4.0 / 3.0);

/// Use identical terrain spacing for LiDAR screening and the final link solve.
pub(super) fn profile_points(distance_m: f64) -> usize {
    ((distance_m / 30.0).ceil() as usize).clamp(10, 600)
}

/// Clutter cannot improve the bare-earth result at fixed antenna elevations.
/// Missing terrain and unresolved surface mounts must still reach preparation.
pub(super) fn keeps_lidar_pair(
    settings: &PropagationSettings,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    distance_m: f64,
    samples: &[ElevationSample],
    threshold_db: f64,
) -> bool {
    if src.antenna_height_reference != HeightReference::Ground
        || dst.antenna_height_reference != HeightReference::Ground
        || !distance_m.is_finite()
        || distance_m <= 0.0
        || samples.iter().any(|sample| {
            sample.source == ElevationSource::Fallback || !sample.elevation_m.is_finite()
        })
    {
        return true;
    }
    let mut bare: Vec<_> = samples.iter().map(|sample| sample.elevation_m).collect();
    let step_m = distance_m / (bare.len().max(2) - 1) as f64;
    let survives = |a: &ResolvedNodeProfile, b: &ResolvedNodeProfile, profile: &[f64]| {
        let budget = a.eirp() + b.antenna_gain_dbi - b.system_loss_db - b.rx_sensitivity_dbm;
        crate::engine::itm_dsm::pair_survives_bare_terrain_with_settings(
            settings,
            frequency_mhz,
            a.antenna_height_agl,
            b.antenna_height_agl,
            step_m,
            profile,
            budget,
            threshold_db,
        )
    };
    if survives(src, dst, &bare) {
        return true;
    }
    bare.reverse();
    survives(dst, src, &bare)
}

fn boosted_horizon_m(ground_m: f64, antenna_agl_m: f64) -> Option<f64> {
    if !ground_m.is_finite() || ground_m < 0.0 || !antenna_agl_m.is_finite() || antenna_agl_m < 0.0
    {
        return None;
    }
    let height = ground_m + antenna_agl_m + ANTENNA_BOOST_M;
    height.is_finite().then(|| {
        EFFECTIVE_EARTH_RADIUS_M
            * (EFFECTIVE_EARTH_RADIUS_M / (EFFECTIVE_EARTH_RADIUS_M + height)).acos()
    })
}

/// Owned by one LinkSolve worker. Endpoint reads are lazy, after FSPL and scope
/// filtering, and their results (including unknowns) are retained for the run.
pub(super) struct ProtoLinkGate<'a> {
    terrain: &'a TerrainManager,
    land_cover: &'a LandCoverManager,
    clutter: &'a LandCoverConfig,
    settings: &'a PropagationSettings,
    frequency_mhz: f64,
    cancel: &'a AtomicBool,
    configuration_revision: u64,
    local_revision: u64,
    land_cover_revision: u64,
    horizons: HashMap<NodeId, Option<f64>>,
}

impl<'a> ProtoLinkGate<'a> {
    pub(super) fn new(
        terrain: &'a TerrainManager,
        land_cover: &'a LandCoverManager,
        clutter: &'a LandCoverConfig,
        settings: &'a PropagationSettings,
        frequency_mhz: f64,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            terrain,
            land_cover,
            clutter,
            settings,
            frequency_mhz,
            cancel,
            configuration_revision: terrain.configuration_revision(),
            local_revision: terrain.local_source_store().revision(),
            land_cover_revision: land_cover.worldcover_configuration_revision(),
            horizons: HashMap::new(),
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.settings.model == PropagationModel::ItmLongleyRice
            && self.settings.itm.is_legacy()
            && (20.0..=20_000.0).contains(&self.frequency_mhz)
    }

    pub(super) fn endpoints_checked(&self) -> usize {
        self.horizons.len()
    }

    fn stable(&self) -> bool {
        self.configuration_revision.is_multiple_of(2)
            && self.configuration_revision == self.terrain.configuration_revision()
            && self.local_revision == self.terrain.local_source_store().revision()
    }

    fn stable_mounts(&self, src: &ResolvedNodeProfile, dst: &ResolvedNodeProfile) -> bool {
        (src.antenna_height_reference == HeightReference::Ground
            && dst.antenna_height_reference == HeightReference::Ground)
            || (self.land_cover_revision.is_multiple_of(2)
                && self.land_cover_revision == self.land_cover.worldcover_configuration_revision())
    }

    fn endpoint_horizon(&mut self, node: &ResolvedNodeProfile) -> Option<f64> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(horizon) = self.horizons.get(&node.id) {
            return *horizon;
        }
        let horizon = (|| {
            // Surface-relative antennas may stand above a DSM that is not
            // prepared yet. Unknown height must not shorten their search range.
            let surface = match node.antenna_height_reference {
                HeightReference::Ground => 0.0,
                HeightReference::Surface if self.settings.itm_dsm.enabled() => return None,
                HeightReference::Surface if !self.clutter.enabled => 0.0,
                HeightReference::Surface => {
                    // Match actual corridor sampling: a cached NLCD tile has
                    // priority even if the noise pass evicted it from RAM.
                    let class = *self
                        .land_cover
                        .generate_class_profile_cached_worker(
                            node.lat, node.lon, node.lat, node.lon, 1, None, 0,
                        )
                        .first()?;
                    if LandCoverClass::from_value(class) == LandCoverClass::NoData {
                        return None;
                    }
                    let height = self.clutter.clutter_height(class);
                    if !height.is_finite() {
                        return None;
                    }
                    height.max(0.0)
                }
            };
            // Cover decoding may have blocked; do not start terrain I/O after
            // cancellation arrived while resolving the mounting surface.
            if self.cancel.load(Ordering::Relaxed) {
                return None;
            }
            let sample = self
                .terrain
                .get_elevation_sample_blocking(node.lat, node.lon);
            if self.cancel.load(Ordering::Relaxed)
                || sample.source == ElevationSource::Fallback
                || !self.stable()
            {
                return None;
            }
            boosted_horizon_m(sample.elevation_m, node.height_agl_over(surface))
        })();
        self.horizons.insert(node.id, horizon);
        horizon
    }

    pub(super) fn keeps_pair(
        &mut self,
        src: &ResolvedNodeProfile,
        dst: &ResolvedNodeProfile,
        distance_m: f64,
    ) -> bool {
        if !self.enabled()
            || !self.stable()
            || !self.stable_mounts(src, dst)
            || !distance_m.is_finite()
            || distance_m < 0.0
        {
            return true;
        }
        let Some(src_horizon) = self.endpoint_horizon(src) else {
            return true;
        };
        let Some(dst_horizon) = self.endpoint_horizon(dst) else {
            return true;
        };
        // Recheck after blocking reads so a changed source generation cannot
        // prune with elevations from an earlier configuration.
        !self.stable()
            || !self.stable_mounts(src, dst)
            || self.cancel.load(Ordering::Relaxed)
            || distance_m <= src_horizon + dst_horizon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lidar_screen_rejects_a_ridge_at_the_final_solves_spacing() {
        let settings = PropagationSettings::default();
        let distance_m = 6000.0;
        let mut samples: Vec<_> = (0..profile_points(distance_m))
            .map(|_| ElevationSample {
                elevation_m: 120.0,
                source: ElevationSource::LocalDem,
            })
            .collect();
        let mut src = crate::graph::models::NodeProfile::default().resolve(None);
        src.antenna_height_reference = HeightReference::Ground;
        src.antenna_height_agl = 10.0;
        let mut dst = src.clone();
        dst.id = src.id + 1;
        let bare: Vec<_> = samples.iter().map(|s| s.elevation_m).collect();
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &settings,
            915.0,
            10.0,
            10.0,
            distance_m / (samples.len() - 1) as f64,
            &bare,
        )
        .path_loss_db;
        let budget =
            src.eirp() + dst.antenna_gain_dbi - dst.system_loss_db - dst.rx_sensitivity_dbm;
        src.tx_power_dbm += loss + 10.0 - budget;
        dst.tx_power_dbm = src.tx_power_dbm;
        let keeps = |samples: &[_]| {
            keeps_lidar_pair(&settings, &src, &dst, 915.0, distance_m, samples, 0.0)
        };
        assert!(keeps(&samples));
        // A narrow ridge between the old ~120 m samples must reach ITM.
        samples[101].elevation_m = 600.0;
        assert!(!keeps(&samples));
    }

    #[test]
    fn lidar_screen_keeps_either_direction_and_uncertain_mounts_or_terrain() {
        let mut src = crate::graph::models::NodeProfile::default().resolve(None);
        src.antenna_height_reference = HeightReference::Ground;
        src.antenna_height_agl = 10.0;
        src.tx_power_dbm = -100.0;
        let mut dst = src.clone();
        dst.id = src.id + 1;
        let settings = PropagationSettings::default();
        let mut samples: Vec<_> = (0..profile_points(3000.0))
            .map(|_| ElevationSample {
                elevation_m: 120.0,
                source: ElevationSource::LocalDem,
            })
            .collect();
        let keeps = |a: &_, b: &_, samples: &[_]| {
            keeps_lidar_pair(&settings, a, b, 915.0, 3000.0, samples, 0.0)
        };
        assert!(!keeps(&src, &dst, &samples));
        // Only the reverse radio has enough power: the pair still needs LiDAR.
        dst.tx_power_dbm = 60.0;
        assert!(keeps(&src, &dst, &samples));
        assert!(keeps(&dst, &src, &samples));
        dst.tx_power_dbm = -100.0;
        dst.antenna_height_reference = HeightReference::Surface;
        assert!(keeps(&src, &dst, &samples));
        dst.antenna_height_reference = HeightReference::Ground;
        samples[50].source = ElevationSource::Fallback;
        assert!(keeps(&src, &dst, &samples));
    }

    #[test]
    fn additive_boost_preserves_high_mounts_and_mountains() {
        let tower = boosted_horizon_m(0.0, 60.96).unwrap();
        assert!(2.0 * tower > 86_000.0);
        assert!(2.0 * boosted_horizon_m(0.0, 0.0).unwrap() < 59_000.0);
        let mountain = boosted_horizon_m(1000.0, 12.192).unwrap();
        assert!(mountain < 195_000.0 && 2.0 * mountain > 195_000.0);
    }

    #[test]
    fn unusable_heights_have_no_pruning_bound() {
        for (ground, agl) in [
            (f64::NAN, 1.0),
            (0.0, f64::INFINITY),
            (-1.0, 1.0),
            (0.0, -1.0),
            (f64::MAX, f64::MAX),
        ] {
            assert!(boosted_horizon_m(ground, agl).is_none());
        }
    }

    #[test]
    #[ignore = "manual qualification; requires RIDGECAST_HORIZON_CASES from the local cached-data evaluation"]
    fn native_horizon_screen_matches_all_saved_network_pairs() {
        let root = tempfile::tempdir().unwrap();
        let input = std::env::var_os("RIDGECAST_HORIZON_CASES")
            .expect("set cached endpoint evaluation path");
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        let mut nodes = std::collections::HashMap::new();
        let mut horizons = std::collections::HashMap::new();
        for row in data["nodes"].as_array().unwrap() {
            let mut node = crate::graph::models::NodeProfile::default().resolve(None);
            node.id = row["id"].as_u64().unwrap().try_into().unwrap();
            node.lat = row["lat"].as_f64().unwrap();
            node.lon = row["lon"].as_f64().unwrap();
            node.antenna_height_agl = row["height_agl_m"].as_f64().unwrap();
            node.antenna_height_reference = crate::graph::models::HeightReference::Ground;
            horizons.insert(
                node.id,
                boosted_horizon_m(row["ground_m"].as_f64().unwrap(), node.antenna_height_agl),
            );
            nodes.insert(node.id, node);
        }
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let settings = crate::engine::propagation::PropagationSettings::default();
        let cancel = AtomicBool::new(false);
        let mut gate = ProtoLinkGate::new(
            &terrain,
            &cover,
            &clutter,
            &settings,
            data["frequency_mhz"].as_f64().unwrap(),
            &cancel,
        );
        // Seed the worker's endpoint cache from already-qualified measurements.
        // Actual endpoint I/O is covered separately by the corridor fixtures.
        gate.horizons = horizons;
        let pairs = data["pairs"].as_array().unwrap();
        let mut pruned = 0;
        for p in pairs {
            let a: NodeId = p["a"].as_u64().unwrap().try_into().unwrap();
            let b: NodeId = p["b"].as_u64().unwrap().try_into().unwrap();
            let keep = gate.keeps_pair(&nodes[&a], &nodes[&b], p["distance_m"].as_f64().unwrap());
            assert_eq!(keep, p["keep"].as_bool().unwrap(), "pair {a} to {b}");
            pruned += usize::from(!keep);
        }
        assert_eq!(gate.endpoints_checked(), nodes.len());
        println!(
            "{}",
            serde_json::json!({"sites":nodes.len(),"pairs":pairs.len(),"pruned":pruned,"native_gate_matches":true})
        );
    }
}
