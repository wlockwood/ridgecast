//! The solve loop: screens each pair, prepares its terrain and clutter, runs the
//! propagation model in both directions and publishes the results in order.

use super::LINK_RECALCULATION_BATCH_SIZE;
use super::context::{PairPlan, RunContext};
use super::lidar::SurfacePass;
use super::optimization;
use super::profile::prepared_link_profile_with_session;
use super::proto_links::{self, ProtoLinkGate};
use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::engine::itm_dsm::{CoarseObstructionUse, SurfaceContext};
use crate::engine::link_budget::free_space_link_ceiling_db;
use crate::engine::parallel::{LinkProfile, calculate_links_parallel_with_settings};
use crate::engine::propagation::ProfileResult;
use crate::engine::terrain::TerrainBatchRequest;
use crate::graph::link_results::{PairOutcome, PairRecord, PruneReason, UnavailableReason};
use crate::graph::models::DirectedLink;
use crate::jobs::CalcMessage;
use rayon::prelude::*;
use std::collections::HashSet;
use std::sync::atomic::Ordering;

/// Clutter heights and classes for a queued profile. The clutter term needs the
/// bare-earth result to compare its two routes against, so it cannot be
/// evaluated until the batch has been solved.
type QueuedClutter = (Vec<f64>, Vec<u8>, CoarseObstructionUse);

/// The profiles queued for the next batch and what the run has accumulated so far.
pub(super) struct SolveState {
    link_profiles: Vec<LinkProfile>,
    link_pairs: Vec<(usize, usize)>,
    link_clutter: Vec<QueuedClutter>,
    /// Whether each queued profile rests on complete data.
    evidence_complete: Vec<bool>,
    /// Completed directed pairs, including pruned and reused ones.
    completed: usize,
    /// Completed links by source row, published in (source, destination) order.
    pending_rows: Vec<Vec<(usize, DirectedLink)>>,
    /// Links collected for the link cache.
    cached_links: Vec<DirectedLink>,
    /// Cleared by anything that makes this run's links depend on missing or substituted data
    /// (fallback terrain, no-data land cover, non-finite results, too many links); only a
    /// fully cacheable run is written to the link cache.
    cacheable: bool,
    surface_evidence_complete: bool,
}

impl SolveState {
    fn new(node_count: usize, surface_evidence_complete: bool, cacheable: bool) -> Self {
        Self {
            link_profiles: Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE),
            link_pairs: Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE),
            link_clutter: Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE),
            evidence_complete: Vec::new(),
            completed: 0,
            pending_rows: vec![Vec::new(); node_count],
            cached_links: Vec::new(),
            cacheable,
            surface_evidence_complete,
        }
    }
}

/// The queued batch as the evaluation of one profile sees it.
struct SolveBatch<'a> {
    link_pairs: &'a [(usize, usize)],
    link_profiles: &'a [LinkProfile],
    link_clutter: &'a [QueuedClutter],
}

impl RunContext {
    /// Solves every pair the earlier phases left, publishing links as they land.
    pub(super) fn solve_pairs(
        &self,
        pairs: &PairPlan<'_>,
        proto_links: &mut ProtoLinkGate<'_>,
        pass: SurfacePass,
    ) {
        let nodes = &self.nodes;
        let tm = &self.tm;
        let link_lidar_storage = &self.link_lidar_storage;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let cache = &self.cache;
        let total = pairs.total;
        let link_inputs = &pairs.resume.link_inputs;
        let resume_cache = &pairs.resume.cache;
        let initial_key = pairs.initial_key;
        let SurfacePass {
            surface_context,
            planning_inputs_complete,
            mut bare_earth_pruned,
            terrain_revision,
        } = pass;
        // Source changes during planning can affect pruning and frozen
        // surface selection too. Publish only a pass stable from its start;
        // a cold acquisition pass primes data for the next complete solve.
        let write_key = self.key_for_current_data();
        // Cleared by anything that makes this run's links depend on missing or substituted data
        // (fallback terrain, no-data land cover, non-finite results, too many links); only a
        // fully cacheable run is written to the link cache.
        let surface_evidence_complete = surface_context.persistent_cache_eligible();
        let mut state = SolveState::new(
            nodes.len(),
            surface_evidence_complete,
            resume_cache.is_none()
                && write_key.is_some()
                && write_key == initial_key
                && planning_inputs_complete.load(Ordering::Relaxed)
                && surface_evidence_complete,
        );

        let _ = tx.send(CalcMessage::Progress(
            0,
            total,
            "Preparing link terrain profiles...".to_string(),
        ));
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::started(
            CalcPhase::PreparingLinkProfiles,
        )]));
        wake.notify();

        if !terrain_revision.0.is_multiple_of(2)
            || tm.configuration_revision() != terrain_revision.0
            || tm.local_source_store().revision() != terrain_revision.1
        {
            bare_earth_pruned.clear();
        }
        if proto_links.enabled() {
            let needed_endpoints = self.collect_needed_endpoints(pairs);
            proto_links.prewarm_endpoints(nodes, &needed_endpoints, |done, total_ep| {
                if done == total_ep || done.is_multiple_of(8) {
                    let _ = tx.send(CalcMessage::Progress(
                        0,
                        total,
                        format!("Sampling site elevations ({done}/{total_ep})..."),
                    ));
                    wake.notify();
                }
            });
            if cancel.load(Ordering::Relaxed) {
                return;
            }
        }

        // Each physical path is prepared once in bounded parallel chunks. The
        // models still run in both directions with their own terminal context.
        // Completed reverse links wait in lightweight row buckets so publication
        // keeps the historical (source index, destination index) order.
        let mut publication_buffer = Vec::with_capacity(LINK_RECALCULATION_BATCH_SIZE);
        for src_index in 0..nodes.len() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Some(candidates) = self.collect_candidates(
                pairs,
                proto_links,
                &bare_earth_pruned,
                &mut state,
                src_index,
            ) else {
                return;
            };
            for chunk in candidates.chunks(LINK_RECALCULATION_BATCH_SIZE / 2) {
                let paths = optimization::map_profile_pairs(chunk, tm, cancel, |session, a, b| {
                    self.prepare_path(session, a, b, &surface_context)
                });
                let Some(paths) = paths else {
                    return;
                };
                if !self.queue_paths(pairs, &mut state, chunk, paths) {
                    return;
                }
                if !self.flush_batch(pairs, &mut state) {
                    return;
                }
            }
            if !self.publish_row(pairs, &mut state, &mut publication_buffer, src_index) {
                return;
            }
        }

        if !tx.send_links(publication_buffer, cancel, wake) {
            cancel.store(true, Ordering::Release);
            return;
        }
        tx.record().set(
            "proto_link_endpoints_checked",
            proto_links.endpoints_checked(),
        );
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(CalcMessage::Phases(vec![PhaseUpdate::finished(
            CalcPhase::PreparingLinkProfiles,
        )]));
        if !self.flush_batch(pairs, &mut state) {
            return;
        }
        if !cancel.load(Ordering::Relaxed) {
            if state.cacheable
                && let (Some(cache), Some(key)) = (&cache, write_key)
            {
                cache.write_if_current(
                    key,
                    &crate::engine::link_cache::CachedLinks {
                        links: state.cached_links,
                        lidar_summary: link_lidar_storage
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone(),
                    },
                    || self.key_for_current_data() == Some(key),
                );
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            self.finish(link_inputs);
            wake.notify();
        }
    }

    /// Drops the pairs the free-space, radio-horizon and bare-earth screens rule
    /// out, publishes reused outcomes, and returns the pairs that need terrain.
    /// `None` when the run was cancelled or the receiver is gone.
    fn collect_candidates(
        &self,
        pairs: &PairPlan<'_>,
        proto_links: &mut ProtoLinkGate<'_>,
        bare_earth_pruned: &HashSet<(usize, usize)>,
        state: &mut SolveState,
        src_index: usize,
    ) -> Option<Vec<(usize, usize)>> {
        let nodes = &self.nodes;
        let target = self.target;
        let global_freq = self.global_freq;
        let snr_marginal = self.snr_marginal;
        let propagation = &self.propagation;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let noise_by_node = &self.noise_by_node;
        let known = &pairs.known;
        let lat_index = pairs.screen.lat_index.as_ref();
        let gate = pairs.screen.gate;
        let src = &nodes[src_index];
        let mut candidates = Vec::new();
        for (dst_index, dst) in nodes.iter().enumerate().skip(src_index + 1) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if src.id == dst.id
                || !crate::engine::link_budget::node_types_can_link(src, dst)
                || target.is_some_and(|id| src.id != id && dst.id != id)
            {
                continue;
            }
            let Some(global_freq) = src.radio.pair_mhz(dst.radio, global_freq) else {
                continue;
            };
            for (a, b) in [(src_index, dst_index), (dst_index, src_index)] {
                if let Some(outcome) = known.get(nodes[a].id, nodes[b].id) {
                    if let Some(link) = outcome.link().filter(|link| link.snr_db >= snr_marginal) {
                        let mut link = link.clone();
                        link.receiver_noise = noise_by_node
                            .get(&link.target_id)
                            .map(crate::engine::ambient_noise::NoiseFloorSelection::from);
                        state.pending_rows[a].push((b, link));
                    }
                    state.completed += 1;
                    tx.record().add("directed_pairs_reused", 1);
                }
            }
            let missing: Vec<_> = [(src_index, dst_index), (dst_index, src_index)]
                .into_iter()
                .filter(|&(a, b)| known.get(nodes[a].id, nodes[b].id).is_none())
                .collect();
            if missing.is_empty() {
                continue;
            }
            let lat_pruned = lat_index
                .as_ref()
                .is_some_and(|idx| idx.out_of_lat_band(src_index, dst_index));
            let (fspl_pruned, distance_m) = if lat_pruned {
                (true, 0.0)
            } else {
                let distance_m = crate::engine::terrain::haversine_distance_m(
                    src.lat, src.lon, dst.lat, dst.lon,
                );
                let fspl_pruned = propagation.supports_optimistic_fspl_gate()
                    && free_space_link_ceiling_db(src, dst, global_freq, distance_m) < gate
                    && free_space_link_ceiling_db(dst, src, global_freq, distance_m) < gate;
                (fspl_pruned, distance_m)
            };
            let horizon_pruned = !fspl_pruned
                && global_freq == self.global_freq
                && !proto_links.keeps_pair(src, dst, distance_m);
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let bare_earth_rejected = !fspl_pruned
                && !horizon_pruned
                && bare_earth_pruned.contains(&(src_index, dst_index));
            if fspl_pruned || horizon_pruned || bare_earth_rejected {
                state.completed += missing.len();
                let reason = if fspl_pruned {
                    PruneReason::OptimisticFreeSpace
                } else if horizon_pruned {
                    PruneReason::RadioHorizon
                } else {
                    PruneReason::BareEarthTerrain
                };
                let records = missing
                    .iter()
                    .map(|&(a, b)| PairRecord {
                        source: nodes[a].id,
                        target: nodes[b].id,
                        outcome: PairOutcome::Pruned { reason },
                    })
                    .collect();
                if !tx.send_records(records, cancel, wake) {
                    return None;
                }
                if horizon_pruned {
                    tx.record().add("proto_links_pruned", missing.len() as u64);
                } else if bare_earth_rejected {
                    tx.record()
                        .add("bare_earth_pairs_reused", missing.len() as u64);
                }
            } else {
                candidates.push((src_index, dst_index));
            }
        }
        Some(candidates)
    }

    /// Prepares one physical path: terrain, clutter and measured overlays, plus the
    /// reverse-direction clutter where it differs.
    fn prepare_path(
        &self,
        session: &mut Option<TerrainBatchRequest>,
        a: usize,
        b: usize,
        surface_context: &SurfaceContext,
    ) -> (optimization::PreparedPath, f64, bool) {
        let nodes = &self.nodes;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let tm = &self.tm;
        let lcm = &self.lcm;
        let cancel = &self.cancel;
        let src = &nodes[a];
        let dst = &nodes[b];
        let _context = crate::engine::download_tracker::set_download_context(
            crate::engine::download_tracker::DownloadContext::link_corridor(src, dst),
        );
        if (lcc.enabled || propagation.itm_dsm.enabled())
            && !lcm.prepare_link_path((src.lat, src.lon), (dst.lat, dst.lon), cancel)
        {
            cancel.store(true, Ordering::Release);
        }
        let distance_m =
            crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
        let num_pts = proto_links::profile_points(distance_m);
        let terrain_revision = tm.configuration_revision();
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
            num_pts,
            cancel,
        );
        let mut complete = prepared_complete
            && samples.iter().all(|sample| {
                sample.source != crate::engine::terrain::ElevationSource::Fallback
                    && sample.elevation_m.is_finite()
            });
        let coarse_enabled = propagation.model
            == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation.itm_dsm.coarse_global_obstruction;
        if coarse_enabled {
            tm.prepare_coarse_obstruction_profile(
                &samples,
                (src.lat, src.lon),
                (dst.lat, dst.lon),
                &|| !cancel.load(Ordering::Relaxed),
            );
        }
        let profile: Vec<_> = samples.iter().map(|sample| sample.elevation_m).collect();
        let classes = if lcc.enabled {
            lcm.generate_class_profile_cached_worker(
                src.lat,
                src.lon,
                dst.lat,
                dst.lon,
                profile.len(),
                None,
                0,
            )
        } else {
            vec![0; profile.len()]
        };
        if lcc.enabled && (classes.len() != profile.len() || classes.contains(&0)) {
            complete = false;
        }
        let clutter: Vec<_> = classes
            .iter()
            .map(|&class| {
                if lcc.enabled {
                    lcc.clutter_height(class)
                } else {
                    0.0
                }
            })
            .collect();
        let overlays = surface_context.overlays_for_path((src.lat, src.lon), (dst.lat, dst.lon));
        let (mut clutter, measured) = crate::engine::itm_dsm::compose_clutter_profile_with_coverage(
            &clutter,
            &classes,
            (src.lat, src.lon),
            (dst.lat, dst.lon),
            &overlays,
            surface_context.settings().itm_dsm.ground_policy,
        );
        let coarse = if coarse_enabled {
            crate::engine::itm_dsm::apply_coarse_obstruction_fallback(
                tm,
                crate::engine::itm_dsm::CoarseProfile {
                    samples: &samples,
                    classes: &classes,
                    start: (src.lat, src.lon),
                    end: (dst.lat, dst.lon),
                    measured: &measured,
                    clutter: &mut clutter,
                    active: &|| !cancel.load(Ordering::Relaxed),
                },
            )
        } else {
            Default::default()
        };
        // Categorical pixels at an exact boundary and measured
        // interval percentiles are directional. Share terrain,
        // but preserve the original reverse raster sampling.
        let reverse = if lcc.enabled || !overlays.is_empty() || coarse_enabled {
            let reverse_classes = if lcc.enabled {
                lcm.generate_class_profile_cached_worker(
                    dst.lat,
                    dst.lon,
                    src.lat,
                    src.lon,
                    profile.len(),
                    None,
                    0,
                )
            } else {
                vec![0; profile.len()]
            };
            if lcc.enabled
                && (reverse_classes.len() != profile.len() || reverse_classes.contains(&0))
            {
                complete = false;
            }
            let categorical: Vec<_> = reverse_classes
                .iter()
                .map(|&class| {
                    if lcc.enabled {
                        lcc.clutter_height(class)
                    } else {
                        0.0
                    }
                })
                .collect();
            let reverse_overlays =
                surface_context.overlays_for_path((dst.lat, dst.lon), (src.lat, src.lon));
            let (mut reverse_clutter, reverse_measured) =
                crate::engine::itm_dsm::compose_clutter_profile_with_coverage(
                    &categorical,
                    &reverse_classes,
                    (dst.lat, dst.lon),
                    (src.lat, src.lon),
                    &reverse_overlays,
                    surface_context.settings().itm_dsm.ground_policy,
                );
            let reverse_coarse = if coarse_enabled {
                let reversed_samples: Vec<_> = samples.iter().rev().copied().collect();
                crate::engine::itm_dsm::apply_coarse_obstruction_fallback(
                    tm,
                    crate::engine::itm_dsm::CoarseProfile {
                        samples: &reversed_samples,
                        classes: &reverse_classes,
                        start: (dst.lat, dst.lon),
                        end: (src.lat, src.lon),
                        measured: &reverse_measured,
                        clutter: &mut reverse_clutter,
                        active: &|| !cancel.load(Ordering::Relaxed),
                    },
                )
            } else {
                Default::default()
            };
            Some(optimization::ReverseClutter {
                clutter: reverse_clutter,
                classes: reverse_classes,
                coarse: reverse_coarse,
            })
        } else {
            None
        };
        if coarse_enabled
            && (!terrain_revision.is_multiple_of(2)
                || terrain_revision != tm.configuration_revision())
        {
            complete = false;
            cancel.store(true, Ordering::Relaxed);
        }
        (
            optimization::PreparedPath {
                terrain: profile,
                clutter,
                classes,
                complete,
                reverse,
                coarse,
            },
            distance_m,
            prepared_complete,
        )
    }

    /// Queues the directions of each prepared path that still need solving.
    /// `false` when the run was cancelled or the receiver is gone.
    fn queue_paths(
        &self,
        pairs: &PairPlan<'_>,
        state: &mut SolveState,
        chunk: &[(usize, usize)],
        paths: Vec<(optimization::PreparedPath, f64, bool)>,
    ) -> bool {
        let nodes = &self.nodes;
        let global_freq = self.global_freq;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let known = &pairs.known;
        for (&(a, b), (path, distance_m, terrain_complete)) in chunk.iter().zip(paths) {
            if !path.complete {
                state.cacheable = false;
            }
            if !terrain_complete
                && propagation.model
                    == crate::engine::propagation::PropagationModel::ItuRP1812Complete
            {
                let missing: Vec<_> = [(a, b), (b, a)]
                    .into_iter()
                    .filter(|&(source, target)| {
                        known.get(nodes[source].id, nodes[target].id).is_none()
                    })
                    .collect();
                state.completed += missing.len();
                let records = missing
                    .iter()
                    .map(|&(source, target)| PairRecord {
                        source: nodes[source].id,
                        target: nodes[target].id,
                        outcome: PairOutcome::Unavailable {
                            reason: UnavailableReason::IncompleteData,
                        },
                    })
                    .collect();
                if !tx.send_records(records, cancel, wake) {
                    return false;
                }
                continue;
            }
            let step_m = distance_m / path.terrain.len().saturating_sub(1).max(1) as f64;
            for (source, destination, reverse) in [(a, b, false), (b, a, true)] {
                if known.get(nodes[source].id, nodes[destination].id).is_some() {
                    continue;
                }
                let Some(global_freq) = nodes[source]
                    .radio
                    .pair_mhz(nodes[destination].radio, global_freq)
                else {
                    continue;
                };
                let mut job = path.direction(
                    &nodes[source],
                    &nodes[destination],
                    global_freq,
                    step_m,
                    reverse,
                );
                job.id = state.link_profiles.len();
                let classes = path.directional_classes(reverse).into_owned();
                let clutter = job.clutter_profile.clone().unwrap_or_default();
                if propagation.model
                    == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                    && lcc.enabled
                    && classes.contains(&0)
                {
                    job.clutter_profile = None;
                }
                state
                    .evidence_complete
                    .push(path.complete && terrain_complete && state.surface_evidence_complete);
                state.link_profiles.push(job);
                let coarse = path.directional_coarse(reverse);
                state.link_clutter.push((clutter, classes, coarse));
                state.link_pairs.push((source, destination));
            }
        }
        true
    }

    /// Solves the queued profiles, keeps links at or above `snr_marginal`, and publishes
    /// them. Returns `false` when the run was cancelled or the receiver is gone.
    fn flush_batch(&self, pairs: &PairPlan<'_>, state: &mut SolveState) -> bool {
        let nodes = &self.nodes;
        let snr_marginal = self.snr_marginal;
        let propagation = &self.propagation;
        let propagation_status = &self.propagation_status;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let total = pairs.total;
        let SolveState {
            link_profiles,
            link_pairs,
            link_clutter,
            completed,
            evidence_complete,
            pending_rows,
            cacheable,
            ..
        } = state;
        if link_profiles.is_empty() {
            return true;
        }

        let results = calculate_links_parallel_with_settings(link_profiles, propagation);
        let evaluate = |(batch_index, result): (usize, ProfileResult)| {
            self.evaluate_profile(
                batch_index,
                result,
                &SolveBatch {
                    link_pairs,
                    link_profiles,
                    link_clutter,
                },
            )
        };
        let evaluated: Vec<_> = if crate::engine::terrain::is_main_thread() {
            results.into_iter().enumerate().map(evaluate).collect()
        } else {
            results.into_par_iter().enumerate().map(evaluate).collect()
        };
        let mut final_links = Vec::new();
        let mut records = Vec::new();
        for (batch_index, ((finite, link), &(source, destination))) in
            evaluated.into_iter().zip(link_pairs.iter()).enumerate()
        {
            if !finite {
                *cacheable = false;
            }
            if let Some((a, b, link)) = link {
                let outcome = if evidence_complete[batch_index] {
                    PairOutcome::evaluated(link.clone(), snr_marginal)
                } else {
                    PairOutcome::Unavailable {
                        reason: UnavailableReason::IncompleteData,
                    }
                };
                records.push(PairRecord {
                    source: link.source_id,
                    target: link.target_id,
                    outcome,
                });
                if link.snr_db >= snr_marginal {
                    final_links.push((a, b, link));
                }
            } else if !cancel.load(Ordering::Relaxed) {
                records.push(PairRecord {
                    source: nodes[source].id,
                    target: nodes[destination].id,
                    outcome: PairOutcome::Unavailable {
                        reason: UnavailableReason::NonFiniteCalculation,
                    },
                });
            }
        }
        if !tx.send_records(records, cancel, wake) {
            return false;
        }

        *completed += link_profiles.len();
        link_profiles.clear();
        evidence_complete.clear();
        link_pairs.clear();
        link_clutter.clear();

        for (source, destination, link) in final_links {
            pending_rows[source].push((destination, link));
        }

        if cancel.load(Ordering::Relaxed)
            || tx
                .send(CalcMessage::Progress(
                    *completed,
                    total,
                    propagation_status.clone(),
                ))
                .is_err()
            || tx
                .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                    CalcPhase::SolvingLinks,
                    *completed,
                    total,
                )]))
                .is_err()
        {
            cancel.store(true, Ordering::Release);
            return false;
        }
        wake.notify();
        true
    }

    /// Applies clutter and antenna gain to one solved profile.
    fn evaluate_profile(
        &self,
        batch_index: usize,
        result: ProfileResult,
        batch: &SolveBatch<'_>,
    ) -> (bool, Option<(usize, usize, DirectedLink)>) {
        let SolveBatch {
            link_pairs,
            link_profiles,
            link_clutter,
        } = batch;
        let nodes = &self.nodes;
        let propagation = &self.propagation;
        let lcc = &self.lcc;
        let cancel = &self.cancel;
        let noise_by_node = &self.noise_by_node;
        if cancel.load(Ordering::Relaxed) {
            return (false, None);
        }
        let (src_index, dst_index) = link_pairs[batch_index];
        let src = &nodes[src_index];
        let dst = &nodes[dst_index];
        let link_prof = &link_profiles[batch_index];
        let mut path_loss = result.path_loss_db;

        // One clutter term covering both routes past it. It
        // subsumes the old terminal-only penalty, which double
        // counted a terminal standing inside its own canopy.
        if lcc.enabled
            && propagation.uses_legacy_clutter_penalty()
            && let Some((clutter, classes, _)) = link_clutter.get(batch_index)
        {
            path_loss += crate::engine::itm_dsm::clutter_excess_db_with_settings(
                propagation,
                path_loss,
                &link_prof.elevation_profile,
                clutter,
                classes,
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                link_prof.tx_height_agl_m,
                link_prof.rx_height_agl_m,
                link_prof.step_m,
                link_prof.freq_mhz,
                lcc,
            );
        }

        // Each end sees the other along its own bearing, so a
        // directional antenna contributes only the gain it has in
        // that direction.
        let elevation = crate::graph::models::ray_elevation_deg(
            link_prof
                .elevation_profile
                .first()
                .copied()
                .unwrap_or(f64::NAN)
                + link_prof.tx_height_agl_m,
            link_prof
                .elevation_profile
                .last()
                .copied()
                .unwrap_or(f64::NAN)
                + link_prof.rx_height_agl_m,
            link_prof.step_m * link_prof.elevation_profile.len().saturating_sub(1) as f64,
        );
        let rsl = src.prediction_for_ray_dbm(
            crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon),
            elevation,
        ) - path_loss
            + dst.gain_for_ray_dbi(
                crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon),
                -elevation,
            )
            - dst.system_loss_db;
        let snr = rsl - dst.rx_sensitivity_dbm;

        let finite = path_loss.is_finite() && rsl.is_finite() && snr.is_finite();
        let mut provenance = crate::engine::propagation::PredictionProvenance::with_settings(
            result.method,
            propagation,
        );
        if let Some((_, _, coarse)) = link_clutter.get(batch_index) {
            provenance.modeled_global_obstruction_used = coarse.estimated;
            provenance.modeled_global_obstruction_missing = coarse.missing;
            provenance.glo_surface_clutter_suppressed = coarse.surface_suppressed;
        }
        let link = finite.then(|| {
            (
                src_index,
                dst_index,
                DirectedLink {
                    source_id: src.id,
                    target_id: dst.id,
                    path_loss_db: path_loss,
                    snr_db: snr,
                    rsl_dbm: rsl,
                    receiver_noise: noise_by_node
                        .get(&dst.id)
                        .map(crate::engine::ambient_noise::NoiseFloorSelection::from),
                    provenance,
                },
            )
        });
        (finite, link)
    }

    /// Publishes a finished source row in order, then reports progress.
    /// `false` when the run was cancelled or the receiver is gone.
    fn publish_row(
        &self,
        pairs: &PairPlan<'_>,
        state: &mut SolveState,
        publication_buffer: &mut Vec<DirectedLink>,
        src_index: usize,
    ) -> bool {
        let propagation_status = &self.propagation_status;
        let cancel = &self.cancel;
        let wake = &self.wake;
        let tx = &self.tx;
        let total = pairs.total;
        let mut row = std::mem::take(&mut state.pending_rows[src_index]);
        row.sort_unstable_by_key(|(destination, _)| *destination);
        let row: Vec<_> = row.into_iter().map(|(_, link)| link).collect();
        if state.cacheable {
            let collected = &mut state.cached_links;
            if collected.len() + row.len() <= crate::engine::link_cache::MAX_LINKS {
                collected.extend(row.iter().cloned());
            } else {
                collected.clear();
                state.cacheable = false;
            }
        }
        publication_buffer.extend(row);
        while publication_buffer.len() >= LINK_RECALCULATION_BATCH_SIZE {
            let batch = publication_buffer
                .drain(..LINK_RECALCULATION_BATCH_SIZE)
                .collect();
            if !tx.send_links(batch, cancel, wake) {
                cancel.store(true, Ordering::Release);
                return false;
            }
        }
        if cancel.load(Ordering::Relaxed)
            || tx
                .send(CalcMessage::Progress(
                    state.completed,
                    total,
                    propagation_status.clone(),
                ))
                .is_err()
            || tx
                .send(CalcMessage::Phases(vec![PhaseUpdate::counted(
                    CalcPhase::SolvingLinks,
                    state.completed,
                    total,
                )]))
                .is_err()
        {
            cancel.store(true, Ordering::Release);
            return false;
        }
        wake.notify();
        true
    }
}
