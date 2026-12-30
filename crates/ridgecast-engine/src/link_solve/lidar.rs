//! The measured-surface (LiDAR) planning pass that precedes the solve.

use super::LINK_RECALCULATION_BATCH_SIZE;
use super::context::{PairPlan, RunContext};
use super::optimization;
use super::profile::prepared_link_profile_with_session;
use super::proto_links::{self, ProtoLinkGate};
use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::itm_dsm::{NetworkPlan, PlannedLink, SurfaceContext};
use crate::engine::link_budget::{FREE_SPACE_GATE_MARGIN_DB, free_space_link_ceiling_db};
use crate::engine::terrain::TerrainBatchRequest;
use crate::jobs::CalcMessage;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Corridors that need measured surfaces, and the pairs the bare-earth screen
/// already ruled out.
type CorridorPlan = (Vec<PlannedLink>, HashSet<(usize, usize)>);

/// What the planning pass hands to the solve.
pub(super) struct SurfacePass {
    pub(super) surface_context: SurfaceContext,
    /// Cleared when any planning input was substituted or missing.
    pub(super) planning_inputs_complete: AtomicBool,
    /// Pairs the bare-earth screen already ruled out.
    pub(super) bare_earth_pruned: HashSet<(usize, usize)>,
    /// Terrain source revisions captured before planning started.
    pub(super) terrain_revision: (u64, u64),
}

impl RunContext {
    /// Works out what the whole run needs from the providers before any
    /// of it is fetched. Crops overlap heavily by construction, so
    /// planning walks each octree once instead of once per crop, and
    /// the answer is the real denominator for how much is left to do.
    ///
    /// Only the pairs that clear the free-space gate are included: the
    /// rest will never ask for a corridor, and planning ground nothing
    /// will read is how a plan becomes an over-estimate.
    pub(super) fn plan_lidar_surfaces(
        &self,
        pairs: &PairPlan<'_>,
        proto_links: &mut ProtoLinkGate<'_>,
    ) -> Option<SurfacePass> {
        let nodes = &self.nodes;
        let target = self.target;
        let propagation = &self.propagation;
        let tm = &self.tm;
        let lcm = &self.lcm;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let total = pairs.total;
        let planning_inputs_complete = AtomicBool::new(true);
        let terrain_revision = (
            tm.configuration_revision(),
            tm.local_source_store().revision(),
        );
        let (corridors, bare_earth_pruned) =
            self.plan_corridors(pairs, proto_links, &planning_inputs_complete)?;
        let sites: Vec<crate::engine::itm_dsm::Site> = nodes
            .iter()
            .filter(|node| {
                target.as_ref().is_none_or(|t| {
                    &node.id == t
                        || corridors
                            .iter()
                            .any(|c| c.a.id == node.id || c.b.id == node.id)
                })
            })
            .map(crate::engine::itm_dsm::Site::new)
            .collect();
        let planning_cancel = cancel.clone();
        let surface_plan = crate::engine::itm_dsm::SurfacePlan::new(
            &sites,
            &corridors,
            lcm,
            propagation,
            &planning_cancel,
        );
        let surface_plan = surface_plan.resolve(&planning_cancel, true);
        let plan = surface_plan.plan(&planning_cancel);
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let _ = tx.send(CalcMessage::Phases(vec![
            if self.plans_measured_surfaces() {
                PhaseUpdate::finished(CalcPhase::PlanningLinks)
            } else {
                PhaseUpdate::skipped(CalcPhase::PlanningLinks)
            },
        ]));
        if let Some(plan) = plan {
            self.fetch_lidar_tiles(&plan, &planning_cancel, pairs.total);
        }
        // Cropping the surfaces is the longest step of a run whose tiles
        // are all cached, and it used to report nothing at all: the status
        // line kept the plan's "N of N tiles cached (100%)" and the bar sat
        // at 0% for the whole build, which reads as a hang.
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::started(
            CalcPhase::BuildingSurfaces,
        )]));
        let prepared = surface_plan.prepare_reporting(&planning_cancel, true, &mut |progress| {
            let _ = tx.send(CalcMessage::Progress(0, total, progress.label()));
            let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                CalcPhase::BuildingSurfaces,
                progress.done,
                progress.total,
            )]));
            wake.notify();
        });
        let prepared = prepared?;
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
            CalcPhase::BuildingSurfaces,
        )]));
        let surface_context = prepared;
        Some(SurfacePass {
            surface_context,
            planning_inputs_complete,
            bare_earth_pruned,
            terrain_revision,
        })
    }

    /// Bare-earth profiles exist only to plan measured surfaces. An ordinary
    /// terrain/ITM solve must not read the whole network once here, churn the
    /// tile cache, then read it again in the real solve.
    fn plans_measured_surfaces(&self) -> bool {
        self.propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && self.propagation.itm_dsm.enabled()
    }

    /// Corridors that could still change under a point cloud, plus the pairs the
    /// bare-earth profile already rules out.
    fn plan_corridors(
        &self,
        pairs: &PairPlan<'_>,
        proto_links: &mut ProtoLinkGate<'_>,
        planning_inputs_complete: &AtomicBool,
    ) -> Option<CorridorPlan> {
        let nodes = &self.nodes;
        let target = self.target;
        let global_freq = self.global_freq;
        let snr_marginal = self.snr_marginal;
        let propagation = &self.propagation;
        let tm = &self.tm;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let known = &pairs.known;
        let lat_index = pairs.screen.lat_index.as_ref();
        let total = pairs.total;
        let mut bare_earth_pruned = std::collections::HashSet::<(usize, usize)>::new();
        let gate = snr_marginal - FREE_SPACE_GATE_MARGIN_DB;
        let mut corridors = Vec::new();
        // These bare-earth profiles exist only to plan measured surfaces. An
        // ordinary terrain/ITM solve must not read the whole network once
        // here, churn the tile cache, then read it again in the real solve.
        let plan_surfaces = propagation.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation.itm_dsm.enabled();
        tx.record().set("surface_planning_required", plan_surfaces);
        if plan_surfaces && proto_links.enabled() {
            let needed_endpoints = self.collect_needed_endpoints(pairs);
            proto_links.prewarm_endpoints(nodes, &needed_endpoints, |done, total_ep| {
                if done == total_ep || done.is_multiple_of(8) {
                    let _ = tx.send(CalcMessage::Progress(
                        0,
                        total,
                        format!("Sampling site elevations ({done}/{total_ep})..."),
                    ));
                    let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::started(
                        CalcPhase::PlanningLinks,
                    )]));
                    wake.notify();
                }
            });
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
        }
        let planning_nodes = if plan_surfaces { nodes.as_slice() } else { &[] };
        for (src_index, src) in planning_nodes.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if tx
                .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                    CalcPhase::PlanningLinks,
                    src_index,
                    nodes.len(),
                )]))
                .is_err()
            {
                cancel.store(true, Ordering::Release);
                return None;
            }
            let mut candidates = Vec::new();
            let peer_indices: Vec<usize> = match &lat_index {
                Some(idx) => idx.peers_in_lat_band(src_index),
                None => ((src_index + 1)..nodes.len()).collect(),
            };
            for dst_index in peer_indices {
                let dst = &nodes[dst_index];
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(ref t) = target
                    && &src.id != t
                    && &dst.id != t
                {
                    continue;
                }
                let Some(global_freq) = src.radio.pair_mhz(dst.radio, global_freq) else {
                    continue;
                };
                if !crate::engine::link_budget::node_types_can_link(src, dst) {
                    continue;
                }
                if known.get(src.id, dst.id).is_some() && known.get(dst.id, src.id).is_some() {
                    continue;
                }
                let distance_m = crate::engine::terrain::haversine_distance_m(
                    src.lat, src.lon, dst.lat, dst.lon,
                );
                if propagation.supports_optimistic_fspl_gate()
                    && free_space_link_ceiling_db(src, dst, global_freq, distance_m) < gate
                    && free_space_link_ceiling_db(dst, src, global_freq, distance_m) < gate
                {
                    continue;
                }
                let keep =
                    global_freq != self.global_freq || proto_links.keeps_pair(src, dst, distance_m);
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if !keep {
                    tx.record().add("proto_surface_pairs_pruned", 1);
                    continue;
                }
                candidates.push((src_index, dst_index));
            }
            for chunk in candidates.chunks(LINK_RECALCULATION_BATCH_SIZE / 2) {
                let planned = optimization::map_profile_pairs(
                    chunk,
                    tm,
                    cancel,
                    |session, src_index, dst_index| {
                        self.plan_corridor(session, src_index, dst_index, planning_inputs_complete)
                    },
                );
                let planned = planned?;
                for (corridor, rejected) in planned {
                    if let Some(corridor) = corridor {
                        corridors.push(corridor);
                    }
                    if let Some(pair) = rejected {
                        bare_earth_pruned.insert(pair);
                    }
                }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        Some((corridors, bare_earth_pruned))
    }

    /// Screens one pair on bare-earth terrain and reports which spans of its
    /// corridor a point cloud could still change.
    fn plan_corridor(
        &self,
        session: &mut Option<TerrainBatchRequest>,
        src_index: usize,
        dst_index: usize,
        planning_inputs_complete: &AtomicBool,
    ) -> (Option<PlannedLink>, Option<(usize, usize)>) {
        let nodes = &self.nodes;
        let global_freq = self.global_freq;
        let snr_marginal = self.snr_marginal;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let tm = &self.tm;
        let lcm = &self.lcm;
        let cancel = &self.cancel;
        let src = &nodes[src_index];
        let dst = &nodes[dst_index];
        let Some(global_freq) = src.radio.pair_mhz(dst.radio, global_freq) else {
            return (None, None);
        };
        let _context = crate::engine::download_tracker::set_download_context(
            crate::engine::download_tracker::DownloadContext::link_corridor(src, dst),
        );
        if (lcc.enabled || propagation.itm_dsm.enabled())
            && !lcm.prepare_link_path((src.lat, src.lon), (dst.lat, dst.lon), cancel)
        {
            return (None, None);
        }
        let distance_m =
            crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
        // Screen using the same bare-earth spacing and captured
        // ITM settings as the final solve, before any LiDAR I/O.
        let points = proto_links::profile_points(distance_m);
        let (samples, prepared_complete) = prepared_link_profile_with_session(
            tm,
            session,
            [
                crate::engine::terrain::GeoPoint {
                    lat: src.lat,
                    lon: src.lon,
                },
                crate::engine::terrain::GeoPoint {
                    lat: dst.lat,
                    lon: dst.lon,
                },
            ],
            points,
            cancel,
        );
        let samples_complete = prepared_complete
            && samples.iter().all(|sample| {
                sample.source != crate::engine::terrain::ElevationSource::Fallback
                    && sample.elevation_m.is_finite()
            });
        if !samples_complete {
            planning_inputs_complete.store(false, Ordering::Relaxed);
        }
        if samples_complete
            && !proto_links::keeps_lidar_pair(
                propagation,
                src,
                dst,
                global_freq,
                distance_m,
                &samples,
                snr_marginal,
            )
        {
            return (None, Some((src_index, dst_index)));
        }
        // Which parts of this corridor a point cloud could
        // still change. A long link is only possible between
        // two sites that are already high, so most of its path
        // is far above anything a surface can represent and
        // the ground under it is bought for nothing. Keep
        // the bounded clearance sampling independent of the
        // viability screen above; it controls which spans
        // reach point-cloud planning.
        let clearance_points = ((distance_m / 100.0).ceil() as usize).clamp(16, 400);
        let (clearance_samples, prepared_complete) = prepared_link_profile_with_session(
            tm,
            session,
            [
                crate::engine::terrain::GeoPoint {
                    lat: src.lat,
                    lon: src.lon,
                },
                crate::engine::terrain::GeoPoint {
                    lat: dst.lat,
                    lon: dst.lon,
                },
            ],
            clearance_points,
            cancel,
        );
        if !prepared_complete
            || clearance_samples.iter().any(|sample| {
                sample.source == crate::engine::terrain::ElevationSource::Fallback
                    || !sample.elevation_m.is_finite()
            })
        {
            planning_inputs_complete.store(false, Ordering::Relaxed);
        }
        let clearance_ground: Vec<_> = clearance_samples
            .into_iter()
            .map(|sample| sample.elevation_m)
            .collect();
        let clearance_classes = if lcc.enabled {
            lcm.generate_class_profile_cached_worker(
                src.lat,
                src.lon,
                dst.lat,
                dst.lon,
                clearance_ground.len(),
                None,
                0,
            )
        } else {
            Vec::new()
        };
        if lcc.enabled && clearance_classes.contains(&0) {
            planning_inputs_complete.store(false, Ordering::Relaxed);
        }
        let obstructable_spans = crate::engine::itm_dsm::obstructable_corridor_spans(
            &crate::engine::itm_dsm::CorridorClearance {
                bare_profile: &clearance_ground,
                classes: &clearance_classes,
                distance_m,
                freq_mhz: global_freq,
                a_height_agl_m: src.antenna_height_agl,
                b_height_agl_m: dst.antenna_height_agl,
            },
        );
        (
            Some(PlannedLink {
                a: crate::engine::itm_dsm::Site::new(src),
                b: crate::engine::itm_dsm::Site::new(dst),
                obstructable_spans,
            }),
            None,
        )
    }

    /// Fetches the whole shortfall as one phase before building anything. Every
    /// surface afterwards reads from disk, so a run's network cost is paid here,
    /// once, against a total that was known before it started.
    fn fetch_lidar_tiles(
        &self,
        plan: &NetworkPlan,
        planning_cancel: &Arc<AtomicBool>,
        total: usize,
    ) {
        let link_lidar_storage = &self.link_lidar_storage;
        let wake = &self.wake;
        let tx = &self.tx;
        let estimate = crate::engine::lidar::plan::mean_cached_tile_bytes(&plan.tiles);
        *link_lidar_storage.lock().unwrap_or_else(|e| e.into_inner()) = Some(
            crate::engine::lidar::plan::describe_lidar_storage(&plan.tiles),
        );
        wake.notify();
        let _ = tx.send(CalcMessage::Progress(
            0,
            total,
            crate::engine::lidar::plan::describe_tile_plan(&plan.tiles, estimate),
        ));

        // Nodes whose ground is already held are complete before
        // the fetch even starts; the rest get a real fraction as it
        // runs, rather than an estimate extrapolated from elapsed
        // time with nothing to extrapolate from.
        let announce = |arrived: &std::collections::HashSet<String>| {
            let stages: Vec<_> = plan.node_fractions(arrived).into_iter().collect();
            if !stages.is_empty() {
                let _ = tx.send(CalcMessage::NodeStages(
                    crate::node_work::NodeWorkStage::FetchingLidar,
                    stages,
                ));
            }
        };

        // Fetch the whole shortfall as one phase before building
        // anything. Every surface afterwards reads from disk, so a
        // run's network cost is paid here, once, against a total
        // that was known before it started.
        tx.record()
            .set("lidar_tiles_missing", plan.tiles.missing_tiles());
        tx.record().set("lidar_prefetch_tiles_ready", 0);
        if plan.tiles.missing_tiles() > 0 {
            // Seeded only once there is something to download. The
            // stage draws as "Fetching LiDAR" on the map, and a
            // fully cached plan reports every node at 1.0, so
            // announcing it unconditionally badged every node with
            // a completed network wait that never happened.
            announce(&std::collections::HashSet::new());
            let report = |progress: &crate::engine::lidar::plan::PrefetchProgress| {
                // Includes cache hits supplied by concurrent work; this
                // is readiness, not a count of HTTP transfers.
                tx.record().set("lidar_prefetch_tiles_ready", progress.done);
                tx.record()
                    .set("lidar_prefetch_tiles_unavailable", progress.failed);
                if let Some(error) = &progress.last_error {
                    tx.record()
                        .set("lidar_prefetch_last_error", error.to_string());
                }
                let _ = tx.send(CalcMessage::Progress(
                    0,
                    total,
                    format!(
                        "Fetching LiDAR: {} of {} tiles ready; {} unavailable{}",
                        progress.done,
                        progress.total,
                        progress.failed,
                        progress
                            .last_error
                            .as_ref()
                            .map(|error| format!(" — {}", error.reason()))
                            .unwrap_or_default()
                    ),
                ));
                let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                    CalcPhase::FetchingLidar,
                    progress.done + progress.failed,
                    progress.total,
                )]));
                announce(&progress.arrived);
            };
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor,
            );
            match crate::engine::lidar::plan::prefetch(&plan.tiles, planning_cancel, report) {
                Ok(fetched) => {
                    tx.record().set("lidar_prefetch_tiles_ready", fetched);
                    tx.record().set(
                        "lidar_prefetch_tiles_unavailable",
                        plan.tiles.missing_tiles().saturating_sub(fetched),
                    );
                    let _ = tx.send(CalcMessage::Progress(
                        0,
                        total,
                        format!(
                            "LiDAR: {fetched} of {} tiles ready; {} unavailable; calculating",
                            plan.tiles.missing_tiles(),
                            plan.tiles.missing_tiles().saturating_sub(fetched)
                        ),
                    ));
                }
                // Offline, or the user stopped the download. The
                // per-crop path still runs and falls back to
                // land-cover clutter, so this reports rather than
                // abandoning the calculation.
                Err(error) => {
                    tx.record().set("lidar_prefetch_error", error.to_string());
                    let _ = tx.send(CalcMessage::Progress(
                        0,
                        total,
                        format!("LiDAR prefetch stopped: {error}"),
                    ));
                }
            }
            // Stopped or complete, the fetch phase is over either
            // way; the status line above says which it was.
            let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
                CalcPhase::FetchingLidar,
            )]));
        } else {
            let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::skipped(
                CalcPhase::FetchingLidar,
            )]));
        }

        // The fetch is the last thing this pass can say about a
        // node on its own; the solve that follows is per link. Hand
        // the badges back rather than leaving every node showing
        // the fetch's final "100%" until the run ends.
        let retired: Vec<_> = plan
            .node_fractions(&std::collections::HashSet::new())
            .into_keys()
            .collect();
        if !retired.is_empty() {
            let _ = tx.send(CalcMessage::NodesRetired(retired));
        }
    }
}
