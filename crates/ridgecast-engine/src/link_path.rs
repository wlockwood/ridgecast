//! Received margin samples along a directed path, shared with offline preparation.

use crate::engine::terrain::TerrainManager;
use crate::graph::{models::ResolvedNodeProfile, routing::MeshNetwork};
use geo_types::Point as Position;
use std::sync::Arc;

fn path_analysis_active(terrain: &TerrainManager, revision: u64, generation: u64) -> bool {
    crate::engine::download_tracker::current_task_active()
        && crate::engine::download_tracker::is_cancel_generation_current(generation)
        && revision == terrain.configuration_revision()
        && revision.is_multiple_of(2)
}

/// Evaluates path loss along the path between two resolved nodes.
/// Produces SNR values using the settings captured when this worker was queued.
///
/// Returns `(position, SNR dB)` for each sample after the source, up to `dst` (the source
/// itself is excluded). Blocking terrain and land-cover reads: run on a worker thread.
pub fn evaluate_link_along_path(
    mesh: &MeshNetwork,
    terrain: &TerrainManager,
    lcm: &crate::engine::landcover::LandCoverManager,
    lcc: &crate::engine::landcover::LandCoverConfig,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    propagation: &crate::engine::propagation::PropagationSettings,
) -> Vec<(Position, f64)> {
    let _download_trigger = crate::engine::download_tracker::set_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
    );
    let mut results = Vec::new();
    let terrain_revision = terrain.configuration_revision();
    let generation = crate::engine::download_tracker::current_download_generation();
    let active = || path_analysis_active(terrain, terrain_revision, generation);
    if !active() {
        return results;
    }
    let distance_m =
        crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
    // Sample at ~30m intervals (matching SRTM1 native resolution) so narrow hilltops are not
    // smoothed away by under-sampling. Bound the background worker to 300 points.
    let num_points = ((distance_m / 30.0).ceil() as usize).clamp(10, 300);
    let terrain_samples = terrain.generate_profile_samples_cancellable(
        src.lat,
        src.lon,
        dst.lat,
        dst.lon,
        num_points,
        &|_| !active(),
    );
    if !active() || terrain_samples.len() != num_points {
        return results;
    }
    if propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
        && propagation.itm_dsm.coarse_global_obstruction
    {
        terrain.prepare_coarse_obstruction_profile(
            &terrain_samples,
            (src.lat, src.lon),
            (dst.lat, dst.lon),
            &active,
        );
        if !active() {
            return results;
        }
    }
    let profile: Vec<f64> = terrain_samples
        .iter()
        .map(|sample| sample.elevation_m)
        .collect();
    let (src_site, dst_site) = (
        crate::engine::itm_dsm::Site::new(src),
        crate::engine::itm_dsm::Site::new(dst),
    );
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plan = crate::engine::itm_dsm::SurfacePlan::cached(
        &[src_site.clone(), dst_site.clone()],
        &[crate::engine::itm_dsm::PlannedLink {
            a: src_site,
            b: dst_site,
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        lcm,
        propagation,
        &cancel,
    );
    let context = plan.prepare(&cancel, false);
    // Cached blob planning can decode a local land-cover tile. Sample only
    // after preparation so cold and warm paths use the same categorical data.
    let mut classes = vec![0; profile.len()];
    let mut clutter = vec![0.0; profile.len()];
    if lcc.enabled && !profile.is_empty() {
        classes =
            lcm.generate_class_profile(src.lat, src.lon, dst.lat, dst.lon, profile.len(), None, 0);
        if classes.len() == profile.len() {
            clutter = classes
                .iter()
                .map(|&class| lcc.clutter_height(class))
                .collect();
        }
    }
    let overlays = context
        .as_ref()
        .map(|context| context.overlays_for_path((src.lat, src.lon), (dst.lat, dst.lon)))
        .unwrap_or_default();
    let (composed, measured) = crate::engine::itm_dsm::compose_clutter_profile_with_coverage(
        &clutter,
        &classes,
        (src.lat, src.lon),
        (dst.lat, dst.lon),
        &overlays,
        propagation.itm_dsm.ground_policy,
    );
    clutter = composed;
    if propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
        && propagation.itm_dsm.coarse_global_obstruction
    {
        crate::engine::itm_dsm::apply_coarse_obstruction_fallback(
            terrain,
            crate::engine::itm_dsm::CoarseProfile {
                samples: &terrain_samples,
                classes: &classes,
                start: (src.lat, src.lon),
                end: (dst.lat, dst.lon),
                measured: &measured,
                clutter: &mut clutter,
                active: &active,
            },
        );
    }
    // Bare earth stays bare: measured clutter is charged as traversal loss.
    let step_m = distance_m / (num_points as f64 - 1.0);

    // Use fully-resolved RF parameters (system defaults already merged).
    // Directional antennas are evaluated along the end-to-end bearing; the
    // great-circle heading barely moves across a link of this length, so the
    // intermediate points reuse it.
    let tx_bearing = crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon);
    let rx_bearing = crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon);
    let rx_gain = dst.gain_toward_dbi(rx_bearing);
    let freq_mhz = mesh.frequency_mhz;
    let tx_level = src.prediction_dbm() + src.pattern_offset_db(tx_bearing);
    let rx_sens = mesh
        .directed_link(src.id, dst.id)
        .and_then(|link| link.receiver_noise.as_ref())
        .map_or(dst.rx_sensitivity_dbm, |noise| {
            noise.effective_noise_floor_dbm
        });

    for i in 1..num_points {
        if !active() {
            return Vec::new();
        }
        let ratio = i as f64 / (num_points - 1) as f64;
        let (lat, lon) =
            crate::engine::terrain::profile_point((src.lat, src.lon), (dst.lat, dst.lon), ratio);
        // Evaluate path loss from TX to this intermediate point using the partial elevation profile.
        // Requires at least 2 points for ITM to produce a valid result.
        let partial_profile = &profile[0..=i];
        let tx_clutter = clutter.first().copied().unwrap_or(0.0);
        let rx_clutter = clutter.get(i).copied().unwrap_or(0.0);
        let tx_h = src.height_agl_over(tx_clutter);
        let rx_h = dst.height_agl_over(rx_clutter);
        let loss =
            crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                propagation,
                freq_mhz,
                tx_h,
                rx_h,
                step_m,
                partial_profile,
                crate::engine::propagation::TerminalContext {
                    receiver_at_start: false,
                    endpoints: Some([(src.lat, src.lon), (lat, lon)]),
                    clutter_profile: if propagation.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                        && lcc.enabled
                        && classes[..=i].contains(&0)
                    {
                        None
                    } else {
                        Some(&clutter[..=i])
                    },
                    tx_height_agl_m: tx_h,
                    rx_height_agl_m: rx_h,
                    tx_clutter_m: tx_clutter,
                    rx_clutter_m: rx_clutter,
                },
            );
        let foliage = if propagation.uses_legacy_clutter_penalty() {
            crate::engine::itm_dsm::clutter_excess_db_with_settings(
                propagation,
                loss.path_loss_db,
                partial_profile,
                &clutter[0..=i],
                &classes[0..=i],
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                tx_h,
                rx_h,
                step_m,
                freq_mhz,
                lcc,
            )
        } else {
            0.0
        };
        let snr = tx_level - loss.path_loss_db - foliage + rx_gain - dst.system_loss_db - rx_sens;
        results.push((Position::new(lon, lat), snr));
    }

    if active() { results } else { Vec::new() }
}
#[cfg(test)]
mod path_analysis_revision_tests {
    use super::*;

    #[test]
    fn settings_update_invalidates_an_inflight_path_analysis() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            Default::default(),
        );
        let revision = terrain.configuration_revision();
        let generation = crate::engine::download_tracker::current_download_generation();
        assert!(path_analysis_active(&terrain, revision, generation));
        let mut config = terrain.config();
        config.glo30_vertical_offset_m += 1.0;
        terrain.update_config(config);
        assert!(!path_analysis_active(&terrain, revision, generation));
    }

    #[test]
    fn link_path_plot_follows_the_short_arc_across_the_dateline() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let land_cover =
            crate::engine::landcover::LandCoverManager::new(Some(root.path().join("cover")));
        let node = |lon| {
            crate::graph::models::NodeProfile {
                lat: 0.5,
                lon,
                ..Default::default()
            }
            .resolve(None)
        };
        let points = evaluate_link_along_path(
            &MeshNetwork::new(),
            &terrain,
            &land_cover,
            &crate::engine::landcover::LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            &node(179.99),
            &node(-179.99),
            &Default::default(),
        );
        assert!(points.len() > 2);
        assert!(points.iter().all(|(point, _)| point.x().abs() >= 179.989));
        let terminal = points.last().unwrap().0;
        assert!((terminal.x() + 179.99).abs() < 1e-10);
        assert_eq!(terminal.y(), 0.5);
        let mut source = node(179.99);
        source.calibration = Some(6f64.try_into().unwrap());
        let mut target = node(-179.99);
        target.system_loss_db += 2.;
        let adjusted = evaluate_link_along_path(
            &MeshNetwork::new(),
            &terrain,
            &land_cover,
            &crate::engine::landcover::LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            &source,
            &target,
            &Default::default(),
        );
        assert_eq!(adjusted.len(), points.len());
        for ((_, before), (_, after)) in points.iter().zip(adjusted) {
            assert!((after - before - 4.).abs() < 1e-6);
        }
    }
}
