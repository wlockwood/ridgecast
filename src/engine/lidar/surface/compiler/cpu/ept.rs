//! Bounded parallel EPT readers. Outcomes remain transactional until merged.
use super::*;
use crate::engine::download_tracker;
use crate::engine::lidar::{
    net::TrackedBatch,
    report::{FailedNode, FailureStage, fatal},
};

/// Result of reading one EPT node. The `bool`s record whether a corrupt cached copy was met
/// on the way (and, for `Complete`, replaced).
pub(crate) enum NodeOutcome {
    Complete {
        aggregate: NodeAggregate,
        recovered: bool,
    },
    Failed(FailedNode, bool),
    /// The node did not fit the parallel memory budget; the caller should retry it alone.
    Sequential {
        corrupted: bool,
    },
}

/// One batch of tiles decoded in parallel against a shared memory `allowance`.
pub(crate) struct DecodeWave<'a> {
    pub plan: &'a PlannedTiles,
    pub tiles: &'a [PlannedTile],
    pub pairs: &'a [SurfacePair],
    pub client: &'a reqwest::blocking::Client,
    pub batch: Option<&'a TrackedBatch>,
    pub allowance: u64,
    pub cancel: &'a AtomicBool,
    pub generation: u64,
}

/// Memory a wave charges per tile for the native LAZ reader's internal state.
pub(crate) const NATIVE_SLOT_BYTES: u64 = 384 * 1024 * 1024;
/// Memory reserved per tile for its `NodeAggregate` staging map.
pub(crate) const AGGREGATE_BYTES: u64 = 32 * 1024 * 1024;

/// Independent readers share the caller's remaining bytes, including their
/// transactional aggregates. Actual payload/codec peaks are checked per reader.
pub(crate) fn decode_wave_width(workers: usize, available: u64, remaining: usize) -> usize {
    workers
        .min(usize::try_from(available / NATIVE_SLOT_BYTES).unwrap_or(usize::MAX))
        .min(remaining)
}

/// Decodes every tile of the wave on the rayon pool, returning outcomes in tile order.
/// `Err` only for fatal errors (cancel, offline, resource limits); per-node read problems come
/// back as `NodeOutcome::Failed`. Blocking; worker threads only.
pub(crate) fn decode_wave(wave: DecodeWave<'_>) -> SurfaceResult<Vec<NodeOutcome>> {
    let policy = download_tracker::current_download_policy();
    let task = download_tracker::current_task_cancellation();
    let request = download_tracker::current_request_context();
    let config = runtime::current_config();
    let trace = super::super::capture_trace();
    // The download policy, task cancellation, config, trace and memory allowance are all
    // thread-local, so each rayon worker must re-establish them from values captured here.
    wave.tiles
        .par_iter()
        .map(|tile| {
            let work = || {
                memory::with_available(wave.allowance, || {
                    download_tracker::with_download_policy(policy, || {
                        runtime::with_config(config, || {
                            let execute = || decode_node(&wave, tile);
                            let execute = || {
                                if let Some(trace) = trace.clone() {
                                    trace.run(execute)
                                } else {
                                    execute()
                                }
                            };
                            let _context =
                                request.clone().map(download_tracker::set_download_context);
                            if let Some(task) = task.clone() {
                                download_tracker::with_task_cancellation(task, execute)
                            } else {
                                execute()
                            }
                        })
                    })
                })
            };
            work()
        })
        .collect()
}

/// Fetches (or reads from cache) and decodes one node into a [`NodeAggregate`], with at most
/// two attempts. A decode or reader failure on a cached copy invalidates it and retries with
/// a fresh fetch; a second failure is recorded as `Failed`. Memory-budget refusals that
/// leave room to try again alone become `Sequential`.
fn decode_node(wave: &DecodeWave<'_>, tile: &PlannedTile) -> SurfaceResult<NodeOutcome> {
    let plan = wave.plan;
    let _lease = crate::engine::lidar::cache::lease_tile(&plan.base_url, &tile.key);
    let label = format!("{:.1} m LiDAR grid", plan.detail.requested_grid_spacing_m);
    let bounds = geographic_bounds(&plan.frame, tile.bounds);
    let check = || {
        if wave.cancel.load(Ordering::Relaxed)
            || !download_tracker::current_task_active()
            || !download_tracker::is_cancel_generation_current(wave.generation)
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    let mut corruption = false;
    for attempt in 1..=2 {
        check()?;
        memory::take_admission_refusal();
        let mut stage = FailureStage::Fetch;
        let mut identity = None;
        let mut cached = false;
        let outcome: SurfaceResult<NodeAggregate> = (|| {
            let candidate = {
                let _span = super::super::span(super::super::BuildStage::Read, 0, 1);
                fetch_tile_candidate(
                    wave.client,
                    &plan.base_url,
                    &tile.key,
                    bounds,
                    &label,
                    wave.batch,
                    TileFetchPolicy {
                        bypass_cache: attempt == 2,
                        mirrors: plan.asset_mirrors.as_deref(),
                        cancel: Some(wave.cancel),
                        require_cache: false,
                    },
                )?
            };
            identity = Some(candidate.identity);
            cached = candidate.cached;
            check()?;
            stage = FailureStage::Reader;
            // The encoded bytes stay resident while the reader runs, so they and the
            // aggregate come out of what the native reader may use.
            let native_available = wave
                .allowance
                .saturating_sub(candidate.bytes.capacity() as u64)
                .saturating_sub(AGGREGATE_BYTES);
            let mut reader = memory::with_available(native_available, || {
                native::reader_cancellable(std::io::Cursor::new(candidate.bytes), wave.cancel)
            })?;
            stage = FailureStage::Decode;
            let mut aggregate = NodeAggregate::new(
                reader.header().number_of_points(),
                wave.pairs.len(),
                AGGREGATE_BYTES,
            )?;
            let result = decode_point_chunks_scaled(
                &mut reader,
                DecodeArea {
                    frame: &plan.frame,
                    crs: plan.crs,
                    rings: &plan.rings,
                    crops: &plan.crops,
                },
                plan.vertical_scale_m,
                wave.cancel,
                |chunk| aggregate.ingest(wave.pairs, chunk, wave.cancel),
            );
            match result {
                Err(error) if error.code == SurfaceErrorCode::SurfaceTooLarge => return Err(error),
                other => other?,
            };
            check()?;
            Ok(aggregate)
        })();
        match outcome {
            Ok(aggregate) => {
                return Ok(NodeOutcome::Complete {
                    aggregate,
                    recovered: corruption,
                });
            }
            Err(error)
                if error.code == SurfaceErrorCode::SurfaceTooLarge
                    && (stage != FailureStage::Fetch || memory::take_admission_refusal()) =>
            {
                return Ok(NodeOutcome::Sequential {
                    corrupted: corruption,
                });
            }
            Err(error) if fatal(&error) => {
                return Err(if corruption {
                    SurfaceError::new(
                        error.code,
                        format!(
                            "replacement of corrupt cached node {} refused: {}",
                            tile.key, error.detail
                        ),
                    )
                } else {
                    error
                });
            }
            Err(error) => {
                if stage != FailureStage::Fetch {
                    if let Some(identity) = identity {
                        crate::engine::lidar::cache::invalidate_tile(
                            &plan.base_url,
                            &tile.key,
                            identity,
                        );
                    }
                    if cached && attempt == 1 {
                        corruption = true;
                        continue;
                    }
                }
                return Ok(NodeOutcome::Failed(
                    FailedNode {
                        key: tile.key.clone(),
                        bounds: [tile.bounds.0, tile.bounds.1, tile.bounds.2, tile.bounds.3],
                        stage,
                        error,
                        cached_candidate: cached || corruption,
                        attempts: attempt,
                    },
                    corruption,
                ));
            }
        }
    }
    Err(SurfaceError::new(
        SurfaceErrorCode::PdalFailed,
        "node reader exhausted its bounded attempts",
    ))
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn ample_memory_can_admit_every_cpu_worker() {
        assert_eq!(decode_wave_width(32, 32 * NATIVE_SLOT_BYTES, 100), 32);
    }

    #[test]
    fn decode_waves_follow_memory_and_remaining_work() {
        assert_eq!(decode_wave_width(32, 3 * NATIVE_SLOT_BYTES - 1, 100), 2);
        assert_eq!(decode_wave_width(32, 32 * NATIVE_SLOT_BYTES, 3), 3);
        assert_eq!(decode_wave_width(32, NATIVE_SLOT_BYTES - 1, 100), 0);
        assert_eq!(decode_wave_width(32, u64::MAX, 0), 0);
        assert_eq!(decode_wave_width(128, 128 * NATIVE_SLOT_BYTES, 256), 128);
    }
}
