//! Sequential chart preparation over the same physical model as the desktop profile.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::app::link_profile_jobs::{ProfileManagers, build_profile_snapshot};
use crate::engine::download_tracker;
use crate::export_job::ExportControl;
use crate::graph::models::NodeId;
use crate::link_profile::{ProfileFrame, ProfileSnapshot};

use super::WebMapExportError;
use super::model::{PairKey, WebMapCapture, crosses_antimeridian, finite};

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum WebProfileStatus {
    Available(Box<WebProfile>),
    Unavailable { reason: String },
}

impl WebProfileStatus {
    pub(crate) fn available(profile: WebProfile) -> Self {
        Self::Available(Box::new(profile))
    }

    pub(crate) fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }

    fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct WebProfile {
    pub(crate) distance_m: Vec<f64>,
    pub(crate) terrain_m: Vec<f64>,
    pub(crate) surface_m: Vec<f64>,
    pub(crate) ray_m: Vec<f64>,
    pub(crate) fresnel_lower_m: Vec<f64>,
    pub(crate) fresnel_upper_m: Vec<f64>,
    pub(crate) fresnel_60_lower_m: Vec<f64>,
    pub(crate) direct_ray_clear: Option<bool>,
    pub(crate) minimum_clearance_ratio: Option<f64>,
    pub(crate) provenance: String,
    pub(crate) prepared_unix_seconds: Option<u64>,
    pub(crate) preparation_ms: u64,
    pub(crate) directions: [WebProfileDirection; 2],
}

#[derive(Serialize)]
pub(crate) struct WebProfileDirection {
    pub(crate) source_id: NodeId,
    pub(crate) target_id: NodeId,
    pub(crate) path_loss_db: Option<f64>,
    pub(crate) rsl_dbm: Option<f64>,
    pub(crate) snr_db: Option<f64>,
    pub(crate) reference_level_dbm: Option<f64>,
    pub(crate) clutter_loss_db: Option<f64>,
    pub(crate) reason: Option<String>,
}

pub(crate) fn build_web_profiles(
    capture: &WebMapCapture,
    pairs: &[PairKey],
    control: &ExportControl,
    progress: impl Fn(usize, usize),
    emit: impl FnMut(PairKey, WebProfileStatus) -> Result<(), WebMapExportError>,
) -> Result<(), WebMapExportError> {
    let check = || {
        if control.canceled()
            || !download_tracker::is_cancel_generation_current(capture.download_generation)
        {
            Err(WebMapExportError::Canceled)
        } else if !capture.profile_settings_current() {
            Err(WebMapExportError::Failed(
                "Terrain or land-cover settings changed while profiles were being exported. Start the export again to use the new settings.".into(),
            ))
        } else {
            Ok(())
        }
    };
    check()?;
    if pairs.is_empty() {
        return Ok(());
    }
    let population = capture.population.fork_for_site_scan();
    with_cancellation_bridge(&check, |surface_cancel| {
        download_tracker::with_download_generation(capture.download_generation, || {
            emit_profiles(
                pairs,
                &check,
                |pair| {
                    let Some(identity) = capture.profile_identity(pair) else {
                        return WebProfileStatus::unavailable(
                            "The endpoint or its radio settings are invalid.",
                        );
                    };
                    prepare_pair(identity.source.lon, identity.target.lon, || {
                        let start = Instant::now();
                        build_profile_snapshot(
                            &identity,
                            ProfileManagers {
                                terrain: &capture.terrain,
                                land_cover: &capture.land_cover,
                                population: &population,
                            },
                            surface_cancel,
                            &|| surface_cancel.load(Ordering::Relaxed) || check().is_err(),
                            true,
                        )
                        .map(|snapshot| {
                            let preparation_ms =
                                start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                            let prepared_unix_seconds = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .ok()
                                .map(|duration| duration.as_secs());
                            WebProfile::from_snapshot(
                                pair,
                                &snapshot,
                                prepared_unix_seconds,
                                preparation_ms,
                            )
                        })
                    })
                },
                progress,
                emit,
            )
        })
    })
}

/// Surface compilation takes a boolean flag, while the download tracker takes a logical task
/// flag. One watcher signals both for the lifetime of the batch, including while a fetch blocks.
fn with_cancellation_bridge<T>(
    check: &(impl Fn() -> Result<(), WebMapExportError> + Sync),
    operation: impl FnOnce(&Arc<AtomicBool>) -> T,
) -> T {
    let surface = Arc::new(AtomicBool::new(false));
    let acquisition = Arc::new(AtomicU64::new(1));
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        let acquisition_flag = Arc::clone(&acquisition);
        let surface_flag = Arc::clone(&surface);
        scope.spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                wait.recv_timeout(Duration::from_millis(20))
            {
                if check().is_err() {
                    surface_flag.store(true, Ordering::Relaxed);
                    acquisition_flag.store(0, Ordering::Relaxed);
                    break;
                }
            }
        });
        let result = download_tracker::with_task_cancellation(acquisition, || operation(&surface));
        drop(done);
        result
    })
}

fn emit_profiles(
    pairs: &[PairKey],
    check: &dyn Fn() -> Result<(), WebMapExportError>,
    mut prepare: impl FnMut(PairKey) -> WebProfileStatus,
    progress: impl Fn(usize, usize),
    mut emit: impl FnMut(PairKey, WebProfileStatus) -> Result<(), WebMapExportError>,
) -> Result<(), WebMapExportError> {
    for (index, &pair) in pairs.iter().enumerate() {
        check()?;
        let status = prepare(pair);
        check()?;
        emit(pair, status)?;
        progress(index + 1, pairs.len());
    }
    check()
}

fn prepare_pair(
    a_lon: f64,
    b_lon: f64,
    prepare: impl FnOnce() -> Result<WebProfile, String>,
) -> WebProfileStatus {
    if crosses_antimeridian(a_lon, b_lon) {
        return WebProfileStatus::unavailable(
            "Terrain profile unavailable for a link crossing the antimeridian (180° longitude).",
        );
    }
    match prepare() {
        Ok(profile) => WebProfileStatus::available(profile),
        Err(reason) => WebProfileStatus::unavailable(reason),
    }
}

impl WebProfile {
    fn from_snapshot(
        pair: PairKey,
        snapshot: &ProfileSnapshot,
        prepared_unix_seconds: Option<u64>,
        preparation_ms: u64,
    ) -> Self {
        let evaluation = &snapshot.evaluation;
        let geometry = &snapshot.geometry;
        let frame = ProfileFrame {
            path_length_m: evaluation.distance_m,
            flatten: false,
        };
        let mut profile = Self {
            distance_m: Vec::with_capacity(geometry.samples.len()),
            terrain_m: Vec::with_capacity(geometry.samples.len()),
            surface_m: Vec::with_capacity(geometry.samples.len()),
            ray_m: Vec::with_capacity(geometry.samples.len()),
            fresnel_lower_m: Vec::with_capacity(geometry.samples.len()),
            fresnel_upper_m: Vec::with_capacity(geometry.samples.len()),
            fresnel_60_lower_m: Vec::with_capacity(geometry.samples.len()),
            direct_ray_clear: geometry.direct_ray_clear,
            minimum_clearance_ratio: geometry.minimum_clearance_ratio.and_then(finite),
            prepared_unix_seconds,
            preparation_ms,
            provenance: format!(
                "Prepared for this export · {} · {:.3} MHz · Ground elevation: {} · {} · Land-cover clutter {}",
                evaluation.provenance.badge(),
                evaluation.freq_mhz,
                evaluation.terrain_source_summary,
                crate::app::ui::link_profile::inputs::surface_summary(&evaluation.surface_status)
                    .text,
                if snapshot.input.land_cover.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
            ),
            directions: [(pair.a, pair.b), (pair.b, pair.a)].map(|(source_id, target_id)| {
                let result = &snapshot.budgets[usize::from(source_id != pair.a)];
                let budget = result.as_ref().ok().map(|direction| &direction.budget);
                WebProfileDirection {
                    source_id,
                    target_id,
                    path_loss_db: budget.and_then(|budget| finite(budget.path_loss_db)),
                    rsl_dbm: budget.and_then(|budget| finite(budget.received_level_dbm)),
                    snr_db: budget.and_then(|budget| finite(budget.fade_margin_db)),
                    reference_level_dbm: budget
                        .and_then(|budget| finite(budget.reference_level_dbm)),
                    clutter_loss_db: budget.and_then(|budget| finite(budget.clutter_loss_db)),
                    reason: result.as_ref().err().cloned(),
                }
            }),
        };
        for sample in &geometry.samples {
            let x = sample.distance_from_a_m;
            profile.distance_m.push(chart_m(x));
            profile
                .terrain_m
                .push(chart_m(frame.terrain_y(x, sample.ground_m)));
            profile
                .surface_m
                .push(chart_m(frame.terrain_y(x, sample.surface_m)));
            profile
                .ray_m
                .push(chart_m(frame.ray_sample(sample, &geometry.endpoints, 0.0)));
            profile.fresnel_lower_m.push(chart_m(frame.ray_sample(
                sample,
                &geometry.endpoints,
                -1.0,
            )));
            profile.fresnel_upper_m.push(chart_m(frame.ray_sample(
                sample,
                &geometry.endpoints,
                1.0,
            )));
            profile.fresnel_60_lower_m.push(chart_m(frame.ray_sample(
                sample,
                &geometry.endpoints,
                -0.6,
            )));
        }
        profile
    }
}

fn chart_m(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::LinkEvaluationIdentity;
    use crate::engine::parallel::LinkEvaluation;
    use crate::engine::path_budget::{ReferenceLevel, budget};
    use crate::link_profile::{DirectionalBudget, ProfileDiagnosticsRequest, analyze_profile};

    const PAIRS: [PairKey; 2] = [PairKey { a: 1, b: 2 }, PairKey { a: 1, b: 3 }];

    fn snapshot() -> ProfileSnapshot {
        let mut source = crate::headless::link::default_receiver();
        source.id = 1;
        source.tx_power_dbm = 10.0;
        let mut target = source.clone();
        target.id = 2;
        target.lon += 0.05;
        target.tx_power_dbm = 23.0;
        let evaluation = Arc::new(LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 100.0,
            distance_m: 4_200.0,
            profile: vec![100.0, 102.0, 106.0, 111.0, 112.0],
            terrain_profile: vec![100.0, 102.0, 106.0, 111.0, 112.0],
            clutter_profile: vec![0.0, 1.0, 25.0, 4.0, 0.0],
            landcover_classes: vec![0; 5],
            landcover_loss_db: 5.0,
            tx_height_m: 7.0,
            rx_height_m: 15.0,
            freq_mhz: 915.0,
            fallback_samples: 0,
            terrain_source_summary: "Synthetic ground".into(),
            provenance: Default::default(),
        });
        let endpoints = [source.clone(), target.clone()];
        let geometry = analyze_profile(
            ProfileDiagnosticsRequest {
                evaluation: &evaluation,
                endpoints: &endpoints,
                configured_heights_m: [7.0, 15.0],
            },
            &|| false,
        )
        .unwrap();
        let budgets = [0, 1].map(|index| {
            let budget = budget(
                &evaluation,
                &endpoints[index],
                &endpoints[1 - index],
                -110.0 + 4.0 * index as f64,
                ReferenceLevel::NoiseFloor,
                100.0 + 2.0 * index as f64,
                index == 1,
            );
            Ok(DirectionalBudget {
                budget,
                noise: None,
            })
        });
        ProfileSnapshot {
            input: crate::link_eval::ProfileInput {
                source,
                target,
                frequency_mhz: 915.0,
                land_cover: Default::default(),
                propagation: Default::default(),
            },
            terrain_config: Default::default(),
            ambient_noise: Default::default(),
            evaluation,
            geometry,
            budgets,
            surface_classes: Vec::new(),
        }
    }

    #[test]
    fn web_map_profiles_preserve_direction_and_desktop_frame() {
        let mut snapshot = snapshot();
        let profile = WebProfile::from_snapshot(PAIRS[0], &snapshot, Some(42), 17);
        assert_eq!(profile.direct_ray_clear, Some(false));
        assert!(profile.provenance.contains("Synthetic ground"));
        let frame = crate::app::ui::link_profile::plot::ProfileFrame {
            path_length_m: snapshot.evaluation.distance_m,
            flatten: false,
        };
        for (index, sample) in snapshot.geometry.samples.iter().enumerate() {
            let x = sample.distance_from_a_m;
            let ends = &snapshot.geometry.endpoints;
            for (exported, desktop) in [
                (profile.distance_m[index], x),
                (
                    profile.terrain_m[index],
                    frame.terrain_y(x, sample.ground_m),
                ),
                (
                    profile.surface_m[index],
                    frame.terrain_y(x, sample.surface_m),
                ),
                (profile.ray_m[index], frame.ray_sample(sample, ends, 0.0)),
                (
                    profile.fresnel_lower_m[index],
                    frame.ray_sample(sample, ends, -1.0),
                ),
                (
                    profile.fresnel_upper_m[index],
                    frame.ray_sample(sample, ends, 1.0),
                ),
                (
                    profile.fresnel_60_lower_m[index],
                    frame.ray_sample(sample, ends, -0.6),
                ),
            ] {
                assert!((exported - desktop).abs() < 0.005_001);
            }
        }
        assert_eq!(profile.directions[0].source_id, 1);
        assert_eq!(profile.directions[1].source_id, 2);
        assert_ne!(profile.directions[0].snr_db, profile.directions[1].snr_db);
        assert_ne!(
            profile.directions[0].path_loss_db,
            profile.directions[1].path_loss_db
        );
        let reverse_snr = profile.directions[1].snr_db;
        snapshot.budgets[0] = Err("Receiver reference unavailable".into());
        let profile = WebProfile::from_snapshot(PAIRS[0], &snapshot, Some(42), 17);
        assert_eq!(profile.directions[0].snr_db, None);
        assert_eq!(
            profile.directions[0].reason.as_deref(),
            Some("Receiver reference unavailable")
        );
        assert_eq!(profile.directions[1].snr_db, reverse_snr);
        let json = serde_json::to_value(WebProfileStatus::available(profile)).unwrap();
        assert_eq!(json["status"], "available");
        assert_eq!(json["prepared_unix_seconds"], 42);
        assert_eq!(json["preparation_ms"], 17);
        assert!(json["terrain_m"].is_array());
    }

    #[test]
    fn web_map_profiles_report_missing_terrain() {
        let temp = tempfile::tempdir().unwrap();
        let terrain = crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(temp.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let land_cover =
            crate::engine::landcover::LandCoverManager::new(Some(temp.path().join("land-cover")));
        let population = crate::engine::population::PopulationManager::with_sources(
            Some(temp.path().join("population")),
            Vec::new(),
        );
        let source = crate::headless::link::default_receiver();
        let mut target = source.clone();
        target.lon += 0.05;
        let identity = LinkEvaluationIdentity {
            document_epoch: 0,
            authored_revision: 0,
            propagation: Default::default(),
            land_cover: Default::default(),
            ambient_noise: Default::default(),
            frequency_mhz: 915.0,
            source,
            target,
        };
        let status = prepare_pair(identity.source.lon, identity.target.lon, || {
            build_profile_snapshot(
                &identity,
                ProfileManagers {
                    terrain: &terrain,
                    land_cover: &land_cover,
                    population: &population,
                },
                &Arc::new(AtomicBool::new(false)),
                &|| false,
                true,
            )
            .map(|snapshot| WebProfile::from_snapshot(PAIRS[0], &snapshot, None, 0))
        });
        assert!(
            matches!(status, WebProfileStatus::Unavailable { reason } if reason.contains("Terrain or land cover"))
        );
    }

    #[test]
    fn web_map_profiles_stop_on_export_cancel() {
        let control = ExportControl::default();
        let mut prepared = Vec::new();
        let result = emit_profiles(
            &PAIRS,
            &|| control.check().map_err(|_| WebMapExportError::Canceled),
            |pair| {
                prepared.push(pair);
                control.cancel();
                WebProfileStatus::unavailable("fixture")
            },
            |_, _| panic!("must not report progress after cancellation"),
            |_, _| panic!("must not emit a canceled profile"),
        );
        assert!(matches!(result, Err(WebMapExportError::Canceled)));
        assert_eq!(prepared, [PAIRS[0]]);
    }

    #[test]
    fn web_map_profiles_stop_on_sink_limit() {
        let mut prepared = Vec::new();
        let result = emit_profiles(
            &PAIRS,
            &|| Ok(()),
            |pair| {
                prepared.push(pair);
                WebProfileStatus::unavailable("fixture")
            },
            |_, _| panic!("must not report progress for a rejected record"),
            |key, _| {
                assert_eq!(key, PAIRS[0]);
                Err(WebMapExportError::Limit("fixture".into()))
            },
        );
        assert!(matches!(result, Err(WebMapExportError::Limit(_))));
        assert_eq!(prepared, [PAIRS[0]]);
    }

    #[test]
    fn web_map_crossing_pair_has_explicit_profile_status() {
        let status = prepare_pair(179.9, -179.9, || {
            panic!("crossing interpolation is unsupported")
        });
        assert!(
            matches!(status, WebProfileStatus::Unavailable { reason } if reason.contains("antimeridian"))
        );
    }

    #[test]
    fn web_map_profiles_cancel_surface_and_download_task_while_preparing() {
        let control = ExportControl::default();
        with_cancellation_bridge(
            &|| control.check().map_err(|_| WebMapExportError::Canceled),
            |surface| {
                assert!(download_tracker::current_task_active());
                assert!(!surface.load(Ordering::Relaxed));
                control.cancel();
                let deadline = std::time::Instant::now() + Duration::from_secs(1);
                while !surface.load(Ordering::Relaxed) || download_tracker::current_task_active() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "profile cancellation flags stayed live"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        );
        assert!(download_tracker::current_task_active());
    }
}
