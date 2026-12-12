//! Peak admission for one raster build, including buffers in native codecs and
//! output encoders. The enclosing calculation subtracts its retained Arc graph.
use super::*;
use std::cell::Cell;

/// Points decoded per streaming chunk.
pub(super) const CHUNK_POINTS: usize = 4096;
/// Allowance for header/VLR metadata held by the native LAS/LAZ reader.
pub(crate) const NATIVE_METADATA_BYTES: u64 = 32 * 1024 * 1024;
/// Allowance for codec workspace inside native decoders and the zstd compressor.
pub(crate) const NATIVE_CODEC_BYTES: u64 = 128 * 1024 * 1024;
/// Streaming I/O chunk charged alongside every encoded buffer.
pub(crate) const ENCODED_IO_BYTES: u64 = 64 * 1024;
// TLS stores only the caller's immutable remaining allowance, never a shared
// mutable raster. Raster row workers allocate no independent scratch planes.
thread_local! { static AVAILABLE: Cell<u64> = const { Cell::new(u64::MAX) }; }
thread_local! { static ADMISSION_REFUSED: Cell<bool> = const { Cell::new(false) }; }
/// Returns whether this thread's `admit_bytes`/`reserve_encoded` refused since the last call,
/// and clears the flag. Lets callers tell a memory refusal from other failures.
pub(in crate::engine::lidar::surface) fn take_admission_refusal() -> bool {
    ADMISSION_REFUSED.with(|v| v.replace(false))
}

/// Runs `work` with this thread's allowance lowered to at most `bytes` (never raised), then
/// restores the previous allowance, even on unwind.
pub(crate) fn with_available<T>(bytes: u64, work: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            AVAILABLE.with(|v| v.set(self.0));
        }
    }
    let previous = AVAILABLE.with(|v| v.replace(v.get().min(bytes)));
    let _restore = Restore(previous);
    work()
}

/// Succeeds if `bytes` fits the current allowance; otherwise returns `SurfaceTooLarge` and sets
/// the refusal flag. Only checks; nothing is reserved, so callers admit their peak once.
pub(crate) fn admit_bytes(bytes: u64) -> SurfaceResult<()> {
    let available = available();
    if bytes > available {
        ADMISSION_REFUSED.with(|v| v.set(true));
        return Err(too_large(format!(
            "LiDAR simultaneous working set needs {bytes} bytes, above {available} available bytes"
        )));
    }
    Ok(())
}

/// Bytes the current thread may still admit within the configured decoded-memory budget.
/// The service updates that budget in the background; this reads atomics only.
pub(crate) fn available() -> u64 {
    #[cfg(test)]
    if let Some(bytes) = EXACT.with(Cell::get) {
        return bytes.min(AVAILABLE.with(Cell::get));
    }
    AVAILABLE
        .with(Cell::get)
        .min(crate::engine::itm_dsm::decoded_cache_limit())
}

#[cfg(test)]
thread_local! { static EXACT: Cell<Option<u64>> = const { Cell::new(None) }; }

/// Runs `work` with exactly `bytes` available on this thread, ignoring the process-global
/// decoded-cache limit. `with_available` can only lower the allowance, so a test that needs a
/// given admission decision (parallel or serial decode) otherwise depends on whichever other
/// test last changed that global. Call it on the thread that does the work: a rayon worker
/// does not inherit it.
#[cfg(test)]
pub(crate) fn with_exact_available<T>(bytes: u64, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EXACT.with(|v| v.set(self.0));
        }
    }
    let _restore = Restore(EXACT.with(|v| v.replace(Some(bytes))));
    work()
}

/// Admit an encoded buffer before allocating, including its old allocation
/// during growth and the streaming I/O chunk. Cache and HTTP use this same
/// boundary. Prefer geometric growth, but use the exact needed capacity when
/// only that fits; the response byte cap is independent of the RAM allowance.
pub(crate) fn reserve_encoded(
    bytes: &mut Vec<u8>,
    additional: usize,
    limit: usize,
) -> SurfaceResult<()> {
    let needed = bytes
        .len()
        .checked_add(additional)
        .filter(|&n| n <= limit)
        .ok_or_else(|| too_large("LiDAR encoded input exceeds its byte limit"))?;
    let old = bytes.capacity() as u64;
    if needed <= bytes.capacity() {
        return admit_bytes(add(old, ENCODED_IO_BYTES)?);
    }
    let remaining = available().saturating_sub(add(old, ENCODED_IO_BYTES)?);
    if needed as u64 > remaining {
        ADMISSION_REFUSED.with(|v| v.set(true));
        return Err(too_large(
            "LiDAR encoded buffer growth exceeds the remaining working allowance",
        ));
    }
    let preferred = needed.max(bytes.capacity().saturating_mul(2)).min(limit);
    let capacity = if preferred as u64 <= remaining {
        preferred
    } else {
        needed
    };
    bytes
        .try_reserve_exact(capacity - bytes.len())
        .map_err(|e| too_large(format!("could not allocate LiDAR encoded input: {e}")))?;
    // Vec's allocator may supply more than requested. Retain its actual
    // capacity in all later admission, and reject any unexpected excess now.
    admit_bytes(add(add(old, bytes.capacity() as u64)?, ENCODED_IO_BYTES)?)
}

/// Peak bytes the native decoder holds while streaming one chunk of points.
pub(super) fn native_decode_bytes() -> u64 {
    NATIVE_METADATA_BYTES
        + NATIVE_CODEC_BYTES
        + ENCODED_IO_BYTES
        + CHUNK_POINTS as u64 * std::mem::size_of::<DecodedPoint>() as u64
        + native::serial_projection_bytes()
}

pub(super) fn too_large(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}

/// Overflow-checked byte arithmetic; overflow reports `SurfaceTooLarge`.
pub(crate) fn add(a: u64, b: u64) -> SurfaceResult<u64> {
    a.checked_add(b)
        .ok_or_else(|| too_large("LiDAR working-set byte count overflowed"))
}
pub(crate) fn mul(a: usize, b: usize) -> SurfaceResult<u64> {
    a.checked_mul(b)
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| too_large("LiDAR working-set byte count overflowed"))
}

/// Byte estimate for building all crop rasters at once, in bytes unless noted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkingSet {
    /// Total raster cells across all crops.
    pub cells: usize,
    /// Planes and support evidence that stay allocated for the whole build.
    pub persistent: u64,
    /// Planes and transaction buffers held throughout candidate fetch/decode.
    pub ingest_held: u64,
    /// Source-independent phase peak. Encoded capacity is admitted separately
    /// against the remainder after ingest_held and planning metadata.
    pub peak: u64,
}

impl WorkingSet {
    /// Estimates the working set for rasters of the given crop rectangles at `resolution`
    /// (metres per cell). Peak is the persistent planes plus the largest single phase
    /// (ingest, focal pass, directional pass, or output encoding), not their sum.
    pub(crate) fn for_crops(
        crops: &[(f64, f64, f64, f64)],
        resolution: f64,
    ) -> SurfaceResult<Self> {
        let mut cells = 0usize;
        let mut largest = 0usize;
        for &crop in crops {
            let (_, _, count) = raster_dimensions(crop, resolution)?;
            cells = cells
                .checked_add(count)
                .ok_or_else(|| too_large("combined raster size overflowed"))?;
            largest = largest.max(count);
        }
        let persistent = add(
            mul(cells, 12 + std::mem::size_of::<geometry::CellSupport>())?,
            mul(crops.len(), std::mem::size_of::<SurfacePair>() + 6 * 64)?,
        )?;
        // The source-independent minimum excludes encoded input. Its actual
        // capacity (including old + new during growth) is admitted at fetch;
        // Reader construction separately charges it alongside native storage.
        let journal = add(
            mul(cells, std::mem::size_of::<BeforeCell>())?,
            mul(cells.div_ceil(64), 8)?,
        )?;
        let ingest = add(native_decode_bytes().max(ENCODED_IO_BYTES), journal)?;
        let focal = mul(largest, 4 + std::mem::size_of::<geometry::CellSupport>())?;
        let directional = mul(
            largest,
            9 + std::mem::size_of::<geometry::SupportAccumulator>(),
        )?;
        // Largest output is the support sidecar: payload + byte shuffle +
        // compressBound destination; allow a fourth payload for allocator
        // rounding/encoder growth, plus codec workspace and bounded metadata.
        // The one-byte obstruction remains live for support-summary collection.
        let output = add(
            mul(largest, 4 * geometry::CellSupport::ENCODED_BYTES + 1)?,
            NATIVE_CODEC_BYTES + 4 * 1024 * 1024,
        )?;
        let peak = add(persistent, ingest.max(focal).max(directional).max(output))?;
        Ok(Self {
            cells,
            persistent,
            ingest_held: add(persistent, journal)?,
            peak,
        })
    }

    /// Returns `self` if `peak` fits the thread's allowance, else `SurfaceTooLarge` with a
    /// user-facing hint to reduce the area or coarsen the grid.
    pub(crate) fn admit(self) -> SurfaceResult<Self> {
        let limit = available();
        #[cfg(test)]
        let limit = TEST_WORKING_LIMIT.with(|value| value.get().unwrap_or(limit));
        if self.peak > limit {
            return Err(too_large(format!(
                "LiDAR needs at least {} bytes ({} persistent raster bytes), above the available {} bytes; reduce the area or use a coarser grid",
                self.peak, self.persistent, limit
            )));
        }
        Ok(self)
    }
}

/// Pre-modification state of one cell, kept so a failed node can be rolled back.
#[derive(Clone, Copy)]
struct BeforeCell {
    pair: u32,
    index: u32,
    dsm: f32,
    dtm: f32,
    total: u16,
    bare: u16,
    support: geometry::CellSupport,
}

/// One transaction across all crop planes. Failed nodes cannot leave early
/// chunks or acquisition-wide classified-ground resets in the surviving data.
pub(super) struct NodeJournal {
    before: Vec<BeforeCell>,
    seen: Vec<u64>,
    offsets: Vec<usize>,
    classified: Vec<bool>,
    maximum: usize,
}

impl NodeJournal {
    pub(super) fn new(pairs: &[SurfacePair]) -> SurfaceResult<Self> {
        let mut offsets = try_filled_vec(pairs.len(), 0usize)?;
        let mut maximum = 0usize;
        for (pair, offset) in pairs.iter().zip(&mut offsets) {
            *offset = maximum;
            maximum = maximum
                .checked_add(pair.dsm.data.len())
                .ok_or_else(|| too_large("journal size overflowed"))?;
        }
        if pairs.len() > u32::MAX as usize
            || pairs.iter().any(|p| p.dsm.data.len() > u32::MAX as usize)
        {
            return Err(too_large(
                "journal cell address exceeds the admitted representation",
            ));
        }
        // Reserve once: no old journal allocation may coexist with a larger
        // replacement while a node has already modified destination planes.
        let mut before = Vec::new();
        before
            .try_reserve_exact(maximum)
            .map_err(|e| too_large(format!("could not allocate node rollback journal: {e}")))?;
        Ok(Self {
            before,
            seen: try_filled_vec(maximum.div_ceil(64), 0)?,
            offsets,
            classified: try_filled_vec(pairs.len(), false)?,
            maximum,
        })
    }

    /// Starts a node: records each crop's classified-ground flag, which ingest may reset.
    pub(super) fn begin(&mut self, pairs: &[SurfacePair]) {
        for (old, pair) in self.classified.iter_mut().zip(pairs) {
            *old = pair.has_classified_ground;
        }
    }

    /// Saves a cell's state the first time it is touched in this node (bitset `seen` dedups).
    /// The journal is sized for every cell, so exceeding it is an internal error.
    fn remember(&mut self, pairs: &[SurfacePair], pair: usize, index: usize) -> SurfaceResult<()> {
        let address = self.offsets[pair] + index;
        let bit = 1u64 << (address % 64);
        if self.seen[address / 64] & bit != 0 {
            return Ok(());
        }
        if self.before.len() >= self.maximum {
            return Err(too_large("node journal exceeded admitted cell capacity"));
        }
        let p = &pairs[pair];
        self.before.push(BeforeCell {
            pair: pair as u32,
            index: index as u32,
            dsm: p.dsm.data[index],
            dtm: p.dtm.data[index],
            total: p.occupancy.total[index],
            bare: p.occupancy.bare[index],
            support: p.support.cells[index],
        });
        self.seen[address / 64] |= bit;
        Ok(())
    }

    /// Journals every cell `points` can modify, then ingests them. Ground points arriving at a
    /// crop that has no classified ground yet reset the whole DTM plane, so every cell is saved.
    pub(super) fn ingest(
        &mut self,
        pairs: &mut [SurfacePair],
        points: &[DecodedPoint],
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        if points.iter().any(|p| p.is_ground()) && pairs.iter().any(|p| !p.has_classified_ground) {
            for (pair, surface) in pairs.iter().enumerate() {
                for index in 0..surface.dtm.data.len() {
                    if index.is_multiple_of(4096)
                        && (cancel.load(Ordering::Relaxed)
                            || !crate::engine::download_tracker::current_task_active())
                    {
                        return Err(SurfaceError::canceled());
                    }
                    self.remember(pairs, pair, index)?;
                }
            }
        }
        for (number, pair) in pairs.iter().enumerate() {
            for point in points {
                if point.x < pair.dsm.min_x || point.y > pair.dsm.max_y {
                    continue;
                }
                let col = ((point.x - pair.dsm.min_x) / pair.dsm.resolution_m) as usize;
                let row = ((pair.dsm.max_y - point.y) / pair.dsm.resolution_m) as usize;
                if col < pair.dsm.width && row < pair.dsm.height {
                    self.remember(pairs, number, row * pair.dsm.width + col)?;
                }
            }
        }
        ingest_into_tiles(pairs, points);
        Ok(())
    }

    /// Ends the node: `commit` keeps the changes; otherwise every journaled cell and the
    /// classified-ground flags are restored. Either way the journal is emptied for reuse.
    pub(super) fn finish(&mut self, pairs: &mut [SurfacePair], commit: bool) {
        for old in self.before.drain(..) {
            let (number, index) = (old.pair as usize, old.index as usize);
            let address = self.offsets[number] + index;
            self.seen[address / 64] &= !(1u64 << (address % 64));
            if !commit {
                let pair = &mut pairs[number];
                pair.dsm.data[index] = old.dsm;
                pair.dtm.data[index] = old.dtm;
                pair.occupancy.total[index] = old.total;
                pair.occupancy.bare[index] = old.bare;
                pair.support.cells[index] = old.support;
            }
        }
        if !commit {
            for (pair, &old) in pairs.iter_mut().zip(&self.classified) {
                pair.has_classified_ground = old;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_scaling_admits_working_sets_above_old_two_gib_ceiling() {
        let allowance = crate::engine::itm_dsm::decoded_cache_limit();
        if allowance <= 2 * 1024 * 1024 * 1024 {
            return;
        }
        with_available(allowance, || {
            admit_bytes(2 * 1024 * 1024 * 1024 + 1).unwrap();
            assert_eq!(available(), allowance);
        });
    }

    #[test]
    fn raster_memory_growth_refusal_rolls_back_classified_reset_across_crops() {
        let crops = [(0.0, 8.0, 0.0, 8.0), (20.0, 28.0, 0.0, 8.0)];
        let mut pairs = surface_pairs_for_crops(&crops, 1.0).unwrap();
        let cancel = AtomicBool::new(false);
        ingest_into_tiles(
            &mut pairs,
            &[
                DecodedPoint {
                    x: 0.5,
                    y: 7.5,
                    z: 90.0,
                    class: 1,
                },
                DecodedPoint {
                    x: 20.5,
                    y: 7.5,
                    z: 80.0,
                    class: 1,
                },
            ],
        );
        let state = |pairs: &[SurfacePair]| {
            pairs
                .iter()
                .map(|p| {
                    (
                        p.dsm.data.clone(),
                        p.dtm.data.clone(),
                        p.occupancy.total.clone(),
                        p.occupancy.bare.clone(),
                        p.support.cells.clone(),
                        p.has_classified_ground,
                    )
                })
                .collect::<Vec<_>>()
        };
        let before = state(&pairs);
        let mut journal = NodeJournal::new(&pairs).unwrap();
        journal.begin(&pairs);
        journal
            .ingest(
                &mut pairs,
                &[DecodedPoint {
                    x: 0.5,
                    y: 7.5,
                    z: 20.0,
                    class: 2,
                }],
                &cancel,
            )
            .unwrap();
        assert!(pairs.iter().all(|p| p.has_classified_ground));
        assert_ne!(state(&pairs), before);
        let mut body = vec![7; 300];
        let allowance = body.capacity() as u64 + 300 + ENCODED_IO_BYTES;
        let result = with_available(allowance, || reserve_encoded(&mut body, 1, 512));
        journal.finish(&mut pairs, result.is_ok());
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::SurfaceTooLarge);
        assert_eq!(state(&pairs), before);
        journal.begin(&pairs);
        journal
            .ingest(
                &mut pairs,
                &[DecodedPoint {
                    x: 20.5,
                    y: 7.5,
                    z: 10.0,
                    class: 2,
                }],
                &cancel,
            )
            .unwrap();
        journal.finish(&mut pairs, true);
        assert_eq!(pairs[1].occupancy.total[0], 2);
        assert!(pairs[0].dtm.data.iter().all(|&z| z == NODATA));
    }

    #[test]
    fn raster_memory_journal_never_reallocates_during_a_node() {
        let pairs = surface_pairs_for_crops(&[(0.0, 129.0, 0.0, 129.0)], 1.0).unwrap();
        let mut journal = NodeJournal::new(&pairs).unwrap();
        let capacity = journal.before.capacity();
        let allocation = journal.before.as_ptr();
        assert!(capacity >= 129 * 129);
        for index in 0..129 * 129 {
            journal.remember(&pairs, 0, index).unwrap();
        }
        assert_eq!(journal.before.capacity(), capacity);
        assert_eq!(journal.before.as_ptr(), allocation);
    }
}
