//! Shared, retryable TIFF block reads and leases. Geometry stays in the terrain layer.

use super::{FastCompression, FastDecodePlan};
use crate::engine::terrain::{PixelWindow, TerrainReadError};
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak};
use std::time::Duration;

const MIB: usize = 1024 * 1024;
pub(super) const SCRATCH_LIMIT: usize = 128 * MIB;
const MAX_BLOCK_BYTES: usize = 64 * MIB;
const DEFAULT_CACHE_BYTES: usize = 128 * MIB;
static UI_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
const UI_JOBS: usize = 16;

static SCRATCH: LazyLock<(Mutex<usize>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));

pub(super) struct ScratchPermit(usize);
impl ScratchPermit {
    pub(super) fn acquire(
        bytes: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Self, TerrainReadError> {
        if bytes > SCRATCH_LIMIT {
            return Err(TerrainReadError::LimitExceeded(
                "TIFF block scratch exceeds 128 MiB".into(),
            ));
        }
        let mut used = SCRATCH.0.lock().unwrap_or_else(|e| e.into_inner());
        while used.saturating_add(bytes) > SCRATCH_LIMIT {
            if !active() {
                return Err(TerrainReadError::Canceled);
            }
            used = SCRATCH
                .1
                .wait_timeout(used, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if !active() {
            return Err(TerrainReadError::Canceled);
        }
        *used += bytes;
        Ok(Self(bytes))
    }
}
impl Drop for ScratchPermit {
    fn drop(&mut self) {
        let mut used = SCRATCH.0.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(self.0);
        SCRATCH.1.notify_all();
    }
}

#[derive(Debug)]
enum BlockData {
    AllNoData,
    Uniform(f32),
    Pixels(Box<[f32]>),
}

#[derive(Debug)]
struct Block {
    data: BlockData,
    width: usize,
    all_finite: bool,
    bytes: usize,
    last_use: AtomicU64,
}
impl Block {
    fn pixel(&self, x: usize, y: usize) -> f32 {
        match &self.data {
            BlockData::AllNoData => f32::NAN,
            BlockData::Uniform(v) => *v,
            BlockData::Pixels(data) => data[y * self.width + x],
        }
    }
}

/// The last decoded block used by a worker profile. The lease lasts only until
/// the profile leaves the block or finishes.
#[derive(Default)]
pub(in crate::engine::terrain) struct ProfileBlock(Option<(Arc<TiledRaster>, usize, Arc<Block>)>);

impl ProfileBlock {
    fn get(
        &mut self,
        raster: &Arc<TiledRaster>,
        index: usize,
        active: &impl Fn() -> bool,
    ) -> Result<&Block, TerrainReadError> {
        if !active() {
            return Err(TerrainReadError::Canceled);
        }
        if self.0.as_ref().is_none_or(|(source, block_index, _)| {
            !Arc::ptr_eq(source, raster) || *block_index != index
        }) {
            // A cold read may need to evict the previous block.
            self.0 = None;
            self.0 = Some((raster.clone(), index, raster.block(index, active)?));
        }
        Ok(&self.0.as_ref().unwrap().2)
    }
}

/// One decoded block lent to a [`TiledRaster::visit_blocks`] visitor.
pub struct BlockView<'a> {
    /// Raster column and row of the block's top-left pixel.
    pub x0: usize,
    pub y0: usize,
    pub cols: usize,
    pub rows: usize,
    block: &'a Block,
}
impl BlockView<'_> {
    /// Pixel at block-relative `(x, y)`; NaN for NoData.
    pub fn pixel(&self, x: usize, y: usize) -> f32 {
        self.block.pixel(x, y)
    }
}

/// Pins the decoded blocks needed by one batch. Cloning shares allocations.
#[derive(Clone, Debug, Default)]
pub struct PreparedBlocks {
    blocks: Vec<(usize, Arc<Block>)>,
}
impl PreparedBlocks {
    pub fn bytes(&self) -> usize {
        self.blocks.iter().map(|(_, block)| block.bytes).sum()
    }
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub(in crate::engine::terrain) fn all_finite(&self) -> bool {
        self.blocks.iter().all(|(_, block)| block.all_finite)
    }

    fn get(&self, index: usize) -> Option<&Block> {
        let slot = self
            .blocks
            .binary_search_by_key(&index, |(key, _)| *key)
            .ok()?;
        Some(&self.blocks[slot].1)
    }
}

#[derive(Default)]
struct Cache {
    ready: HashMap<usize, Arc<Block>>,
    loading: HashSet<usize>,
    queued: HashSet<usize>,
    failures: HashMap<usize, (String, std::time::Instant)>,
    // Weak records keep memory accounting accurate after eviction while a view still pins data.
    allocations: Vec<Weak<Block>>,
}

struct Accounting {
    entry_bytes: Weak<Mutex<usize>>,
    store_total: Weak<AtomicUsize>,
    reclaim: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// A TIFF source owns one stable file handle and an independently evictable block cache.
/// An error leaves the block absent, so a later request can retry it.
pub struct TiledRaster {
    file: std::fs::File,
    nodata: Option<f32>,
    plan: FastDecodePlan,
    scene_blocks_fit: bool,
    cache: Mutex<Cache>,
    ready: Condvar,
    clock: AtomicU64,
    limit: AtomicUsize,
    automatic: AtomicBool,
    accounting: Mutex<Vec<Accounting>>,
    content_generations: Mutex<Vec<Weak<AtomicU64>>>,
    decode_count: AtomicUsize,
}
impl std::fmt::Debug for TiledRaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TiledRaster")
            .field("width", &self.plan.width)
            .field("height", &self.plan.height)
            .finish_non_exhaustive()
    }
}

pub(super) fn read_exact_at(
    file: &std::fs::File,
    mut dst: &mut [u8],
    mut offset: u64,
) -> io::Result<()> {
    while !dst.is_empty() {
        #[cfg(windows)]
        let result = std::os::windows::fs::FileExt::seek_read(file, dst, offset);
        #[cfg(unix)]
        let result = std::os::unix::fs::FileExt::read_at(file, dst, offset);
        #[cfg(not(any(windows, unix)))]
        let result: io::Result<usize> = Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "positioned TIFF reads are unsupported on this platform",
        ));
        let n = match result {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete TIFF block",
            ));
        }
        offset += n as u64;
        dst = &mut dst[n..];
    }
    Ok(())
}

impl TiledRaster {
    pub(super) fn new(file: std::fs::File, nodata: Option<f32>, plan: FastDecodePlan) -> Self {
        Self {
            file,
            nodata,
            scene_blocks_fit: super::scene_block_plan_fits(&plan),
            plan,
            cache: Mutex::new(Cache::default()),
            ready: Condvar::new(),
            clock: AtomicU64::new(1),
            limit: AtomicUsize::new(DEFAULT_CACHE_BYTES),
            automatic: AtomicBool::new(true),
            accounting: Mutex::new(Vec::new()),
            content_generations: Mutex::new(Vec::new()),
            decode_count: AtomicUsize::new(0),
        }
    }

    pub fn block_dimensions(&self) -> (usize, usize) {
        (self.plan.chunk_width, self.plan.chunk_height)
    }

    pub(in crate::engine::terrain) fn scene_blocks_fit(&self) -> bool {
        self.scene_blocks_fit
    }

    pub fn cached_block_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ready
            .len()
    }

    /// Completeness of an already decoded block, without decoding or reading
    /// pixels. Unknown and evicted blocks return `None`.
    pub fn block_is_all_finite(&self, block_col: usize, block_row: usize) -> Option<bool> {
        if block_col >= self.plan.chunks_across || block_row >= self.plan.chunks_down {
            return None;
        }
        let cache = if crate::engine::terrain::is_main_thread() {
            self.cache.try_lock().ok()?
        } else {
            self.cache.lock().unwrap_or_else(|e| e.into_inner())
        };
        cache
            .ready
            .get(&(block_row * self.plan.chunks_across + block_col))
            .map(|block| block.all_finite)
    }

    #[cfg(test)]
    pub(super) fn decode_count(&self) -> usize {
        self.decode_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn queued_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queued
            .len()
    }

    #[cfg(test)]
    pub(in crate::engine::terrain) fn with_cache_locked_for_test(&self, f: impl FnOnce()) {
        let _guard = self.cache.lock().unwrap();
        f();
    }

    pub fn trim_to_bytes(&self, target_bytes: usize) -> usize {
        self.trim_cache(target_bytes)
    }

    /// Updating retention policy itself does no I/O or buffer destruction.
    pub fn set_cache_limit(&self, bytes: usize) {
        self.limit.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn set_automatic_cache(&self, automatic: bool) {
        self.automatic.store(automatic, Ordering::Relaxed);
    }

    fn retention_allowance(&self) -> usize {
        let limit = self.limit.load(Ordering::Relaxed);
        let own_bytes = self.memory_bytes();
        if self.automatic.load(Ordering::Relaxed) {
            limit.min(
                crate::engine::decoded_memory::allowance(own_bytes as u64).min(usize::MAX as u64)
                    as usize,
            )
        } else {
            let mut records = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            records.retain(|a| a.entry_bytes.strong_count() > 0);
            let store_allowance = records
                .iter()
                .filter_map(|a| a.store_total.upgrade())
                .map(|total| {
                    let other = total.load(Ordering::Relaxed).saturating_sub(own_bytes);
                    limit
                        .saturating_sub(other)
                        .saturating_sub(self.metadata_bytes())
                })
                .min();
            store_allowance.unwrap_or(limit)
        }
    }

    fn reclaim_stores(&self, own_bytes: usize) {
        let limit = self.limit.load(Ordering::Relaxed);
        let over_auto = self.automatic.load(Ordering::Relaxed)
            && (crate::engine::decoded_memory::allowance(own_bytes as u64).min(usize::MAX as u64)
                as usize)
                < own_bytes;
        let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut records = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            records.retain(|a| a.entry_bytes.strong_count() > 0);
            records
                .iter()
                .filter(|a| {
                    over_auto
                        || a.store_total
                            .upgrade()
                            .is_some_and(|total| total.load(Ordering::Relaxed) > limit)
                })
                .filter_map(|a| a.reclaim.clone())
                .collect()
        };
        for reclaim in callbacks {
            reclaim();
        }
    }

    pub(crate) fn attach_content_generation(&self, generation: Weak<AtomicU64>) {
        let mut all = self
            .content_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        all.retain(|v| v.strong_count() > 0);
        if !all.iter().any(|v| v.ptr_eq(&generation)) {
            all.push(generation);
        }
    }

    fn publish_content_generation(&self) {
        let mut all = self
            .content_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        all.retain(|v| {
            if let Some(generation) = v.upgrade() {
                generation.fetch_add(1, Ordering::Relaxed);
                true
            } else {
                false
            }
        });
    }

    pub(super) fn register_budget(self: &Arc<Self>) {
        crate::engine::decoded_memory::register_cache(self, |raster| {
            raster.reclaim_stores(raster.memory_bytes());
            raster.trim_cache(raster.retention_allowance());
        });
    }

    pub(crate) fn metadata_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + (self.plan.offsets.capacity() + self.plan.byte_counts.capacity()) * 8
    }

    pub fn memory_bytes(&self) -> usize {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.allocations.retain(|v| v.strong_count() > 0);
        self.metadata_bytes()
            + cache
                .allocations
                .iter()
                .filter_map(Weak::upgrade)
                .map(|b| b.bytes)
                .sum::<usize>()
    }

    pub(crate) fn attach_store_accounting(
        &self,
        entry_bytes: Weak<Mutex<usize>>,
        store_total: Weak<AtomicUsize>,
        _memory: Weak<crate::engine::decoded_memory::Budget>,
        _tile_ptr: usize,
        reclaim: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let mut records = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        records.retain(|a| a.entry_bytes.strong_count() > 0);
        if let Some(existing) = records
            .iter_mut()
            .find(|a| a.entry_bytes.ptr_eq(&entry_bytes))
        {
            if existing.reclaim.is_none() {
                existing.reclaim = reclaim;
            }
        } else {
            records.push(Accounting {
                entry_bytes,
                store_total,
                reclaim,
            });
        }
        drop(records);
        self.sync_accounting();
    }

    fn sync_accounting(&self) -> usize {
        let bytes = self.memory_bytes();
        let mut records = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        records.retain(|a| {
            let Some(entry) = a.entry_bytes.upgrade() else {
                return false;
            };
            let mut old = entry.lock().unwrap_or_else(|e| e.into_inner());
            if *old == 0 {
                return false;
            }
            if let Some(total) = a.store_total.upgrade() {
                if bytes >= *old {
                    total.fetch_add(bytes - *old, Ordering::Relaxed);
                } else {
                    total.fetch_sub(*old - bytes, Ordering::Relaxed);
                }
            }
            *old = bytes;
            true
        });
        bytes
    }

    /// Evicts up to `excess_bytes` of unpinned cache-owned blocks in LRU order.
    pub(crate) fn trim_excess_bytes(&self, excess_bytes: usize) -> usize {
        if excess_bytes == 0 {
            return 0;
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut victims: Vec<_> = cache
            .ready
            .iter()
            .filter(|(_, b)| Arc::strong_count(b) == 1)
            .map(|(&i, b)| (i, b.last_use.load(Ordering::Relaxed)))
            .collect();
        victims.sort_unstable_by_key(|v| v.1);
        let mut freed = 0usize;
        let mut dropped = Vec::new();
        for (index, _) in victims {
            if freed >= excess_bytes {
                break;
            }
            if cache
                .ready
                .get(&index)
                .is_some_and(|b| Arc::strong_count(b) == 1)
                && let Some(block) = cache.ready.remove(&index)
            {
                freed = freed.saturating_add(block.bytes);
                dropped.push(block);
            }
        }
        drop(cache);
        drop(dropped);
        if freed > 0 {
            self.sync_accounting();
        }
        freed
    }

    /// Evicts only cache-owned blocks. Active leases remain valid and counted.
    pub fn trim_cache(&self, target_bytes: usize) -> usize {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut total: usize = cache.ready.values().map(|b| b.bytes).sum();
        let mut victims: Vec<_> = cache
            .ready
            .iter()
            .filter(|(_, b)| Arc::strong_count(b) == 1)
            .map(|(&i, b)| (i, b.last_use.load(Ordering::Relaxed)))
            .collect();
        victims.sort_unstable_by_key(|v| v.1);
        let mut removed = 0;
        for (index, _) in victims {
            if total <= target_bytes {
                break;
            }
            if cache
                .ready
                .get(&index)
                .is_some_and(|b| Arc::strong_count(b) == 1)
                && let Some(block) = cache.ready.remove(&index)
            {
                total = total.saturating_sub(block.bytes);
                removed += 1;
            }
        }
        drop(cache);
        self.sync_accounting();
        removed
    }

    fn decode(
        &self,
        index: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Arc<Block>, TerrainReadError> {
        let cx = index % self.plan.chunks_across;
        let cy = index / self.plan.chunks_across;
        let rows = (self.plan.height - cy * self.plan.chunk_height).min(self.plan.chunk_height);
        let cols = (self.plan.width - cx * self.plan.chunk_width).min(self.plan.chunk_width);
        let pixels = rows
            .checked_mul(cols)
            .ok_or_else(|| TerrainReadError::LimitExceeded("block dimensions overflow".into()))?;
        let output = pixels
            .checked_mul(4)
            .ok_or_else(|| TerrainReadError::LimitExceeded("block output overflows".into()))?;
        let count = usize::try_from(self.plan.byte_counts[index])
            .map_err(|e| TerrainReadError::LimitExceeded(e.to_string()))?;
        let decomp = if matches!(self.plan.compression, FastCompression::None) {
            0
        } else {
            rows * self.plan.chunk_row_bytes
        };
        if count > MAX_BLOCK_BYTES || decomp > MAX_BLOCK_BYTES || output > MAX_BLOCK_BYTES {
            return Err(TerrainReadError::LimitExceeded(
                "individual TIFF block exceeds 64 MiB".into(),
            ));
        }
        let scratch = count
            .checked_add(decomp)
            .and_then(|v| v.checked_add(output * 2))
            .and_then(|v| v.checked_add(2 * MIB))
            .ok_or_else(|| TerrainReadError::LimitExceeded("block scratch overflow".into()))?;
        let _permit = ScratchPermit::acquire(scratch, active)?;
        let mut input = Vec::new();
        input
            .try_reserve_exact(count)
            .map_err(|e| TerrainReadError::Io(e.to_string()))?;
        input.resize(count, 0);
        read_exact_at(&self.file, &mut input, self.plan.offsets[index])
            .map_err(|e| TerrainReadError::Io(e.to_string()))?;
        if !active() {
            return Err(TerrainReadError::Canceled);
        }
        let mut result: Vec<f32> = Vec::new();
        result
            .try_reserve_exact(pixels)
            .map_err(|e| TerrainReadError::Io(e.to_string()))?;
        self.plan
            .decode_single_chunk(
                cx,
                cy,
                &input,
                &mut Vec::new(),
                &mut None,
                &mut None,
                self.nodata,
                &mut result.spare_capacity_mut()[..pixels],
            )
            .map_err(TerrainReadError::Io)?;
        // SAFETY: decode_single_chunk successfully initialized every requested output pixel.
        unsafe {
            result.set_len(pixels);
        }
        self.decode_count.fetch_add(1, Ordering::Relaxed);
        let all_finite = result.iter().all(|v| v.is_finite());
        let first = result.first().copied().unwrap_or(f32::NAN);
        let data = if result.iter().all(|v| !v.is_finite()) {
            BlockData::AllNoData
        } else if all_finite && result.iter().all(|v| v.to_bits() == first.to_bits()) {
            BlockData::Uniform(first)
        } else {
            BlockData::Pixels(result.into_boxed_slice())
        };
        let bytes = std::mem::size_of::<Block>()
            + match &data {
                BlockData::Pixels(v) => v.len() * 4,
                _ => 0,
            };
        let block = Arc::new(Block {
            data,
            width: cols,
            all_finite,
            bytes,
            last_use: AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed)),
        });
        crate::engine::decoded_memory::budget().track_allocation(
            &block,
            (2, Arc::as_ptr(&block) as usize),
            bytes as u64,
        );
        Ok(block)
    }

    fn block(
        self: &Arc<Self>,
        index: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Arc<Block>, TerrainReadError> {
        if index >= self.plan.chunks_across * self.plan.chunks_down {
            return Err(TerrainReadError::InvalidRequest(
                "TIFF block index is out of range".into(),
            ));
        }
        if crate::engine::terrain::is_main_thread() {
            let cache = self
                .cache
                .try_lock()
                .map_err(|_| TerrainReadError::Pending)?;
            if let Some(b) = cache.ready.get(&index) {
                return Ok(Arc::clone(b));
            }
            if let Some((error, at)) = cache.failures.get(&index)
                && at.elapsed() < Duration::from_millis(250)
            {
                return Err(TerrainReadError::Io(error.clone()));
            }
            drop(cache);
            self.queue(index);
            return Err(TerrainReadError::Pending);
        }
        loop {
            if !active() {
                return Err(TerrainReadError::Canceled);
            }
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(b) = cache.ready.get(&index) {
                b.last_use.store(
                    self.clock.fetch_add(1, Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                return Ok(Arc::clone(b));
            }
            if cache.loading.contains(&index) {
                drop(
                    self.ready
                        .wait_timeout(cache, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner()),
                );
                continue;
            }
            cache.loading.insert(index);
            cache.failures.remove(&index);
            drop(cache);
            let start = std::time::Instant::now();
            let result = self.decode(index, active);
            super::super::fetcher::note_subtile_decode(start.elapsed());
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.loading.remove(&index);
            if let Ok(ref block) = result {
                cache.allocations.push(Arc::downgrade(block));
                cache.ready.insert(index, Arc::clone(block));
            } else if let Err(
                TerrainReadError::Io(ref reason) | TerrainReadError::LimitExceeded(ref reason),
            ) = result
            {
                cache
                    .failures
                    .insert(index, (reason.clone(), std::time::Instant::now()));
            }
            self.ready.notify_all();
            drop(cache);
            if result.is_ok() {
                self.publish_content_generation();
                let own_bytes = self.sync_accounting();
                self.reclaim_stores(own_bytes);
            }
            self.trim_cache(self.retention_allowance());
            if !active() {
                return Err(TerrainReadError::Canceled);
            }
            return result;
        }
    }

    pub(super) fn queue(self: &Arc<Self>, index: usize) {
        if UI_IN_FLIGHT
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |v| {
                (v < UI_JOBS).then_some(v + 1)
            })
            .is_err()
        {
            return;
        }
        let Ok(mut cache) = self.cache.try_lock() else {
            UI_IN_FLIGHT.fetch_sub(1, Ordering::Release);
            return;
        };
        if cache.ready.contains_key(&index)
            || cache.loading.contains(&index)
            || !cache.queued.insert(index)
        {
            UI_IN_FLIGHT.fetch_sub(1, Ordering::Release);
            return;
        }
        drop(cache);
        let this = Arc::clone(self);
        rayon::spawn(move || {
            let _ = this.block(index, &|| true);
            this.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queued
                .remove(&index);
            UI_IN_FLIGHT.fetch_sub(1, Ordering::Release);
        });
    }

    pub fn prepare_blocks(
        self: &Arc<Self>,
        indices: &[usize],
        active: &dyn Fn() -> bool,
    ) -> Result<PreparedBlocks, TerrainReadError> {
        if crate::engine::terrain::is_main_thread() {
            return Err(TerrainReadError::UnsupportedThread);
        }
        if indices.len() > 1_000_000 {
            return Err(TerrainReadError::LimitExceeded(
                "too many requested TIFF blocks".into(),
            ));
        }
        let mut unique = Vec::new();
        unique
            .try_reserve_exact(indices.len())
            .map_err(|e| TerrainReadError::Io(e.to_string()))?;
        unique.extend_from_slice(indices);
        unique.sort_unstable();
        unique.dedup();
        let estimate = unique
            .iter()
            .try_fold(0usize, |sum, &i| {
                if i >= self.plan.chunks_across * self.plan.chunks_down {
                    return None;
                }
                let cx = i % self.plan.chunks_across;
                let cy = i / self.plan.chunks_across;
                let cols =
                    (self.plan.width - cx * self.plan.chunk_width).min(self.plan.chunk_width);
                let rows =
                    (self.plan.height - cy * self.plan.chunk_height).min(self.plan.chunk_height);
                sum.checked_add(
                    cols.checked_mul(rows)?
                        .checked_mul(4)?
                        .checked_add(std::mem::size_of::<Block>())?,
                )
            })
            .ok_or_else(|| TerrainReadError::InvalidRequest("invalid block batch".into()))?;
        if estimate > self.limit.load(Ordering::Relaxed).max(DEFAULT_CACHE_BYTES) {
            return Err(TerrainReadError::LimitExceeded(
                "prepared block batch exceeds the source allowance; use smaller batches".into(),
            ));
        }
        let mut blocks = Vec::with_capacity(unique.len());
        for index in unique {
            blocks.push((index, self.block(index, active)?));
        }
        if !active() {
            return Err(TerrainReadError::Canceled);
        }
        Ok(PreparedBlocks { blocks })
    }

    /// Read interpolation support from the view's existing leases.
    pub(in crate::engine::terrain) fn sample_prepared_pixels(
        &self,
        [x0, x1]: [usize; 2],
        [y0, y1]: [usize; 2],
        [xf, yf]: [f64; 2],
        prepared: &PreparedBlocks,
    ) -> Result<Option<f64>, TerrainReadError> {
        if !crate::engine::download_tracker::current_task_active() {
            return Err(TerrainReadError::Canceled);
        }
        let (cw, ch) = self.block_dimensions();
        let mut values = [0.0; 4];
        let mut last_index = usize::MAX;
        let mut last_block = None;
        for (value, (x, y)) in values
            .iter_mut()
            .zip([(x0, y0), (x1, y0), (x0, y1), (x1, y1)])
        {
            let index = (y / ch) * self.plan.chunks_across + x / cw;
            if index != last_index {
                last_block = prepared.get(index);
                last_index = index;
            }
            let block = last_block.ok_or_else(|| {
                TerrainReadError::Io(
                    "interpolation requires a block outside the prepared view".into(),
                )
            })?;
            *value = block.pixel(x % cw, y % ch);
        }
        Ok(accumulate(values, xf, yf))
    }

    pub fn sample_pixels(
        self: &Arc<Self>,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
        xf: f64,
        yf: f64,
    ) -> Result<Option<f64>, TerrainReadError> {
        self.sample_profile_pixels([x0, x1], [y0, y1], [xf, yf], None)
    }

    pub(in crate::engine::terrain) fn sample_profile_pixels(
        self: &Arc<Self>,
        [x0, x1]: [usize; 2],
        [y0, y1]: [usize; 2],
        [xf, yf]: [f64; 2],
        profile: Option<&mut ProfileBlock>,
    ) -> Result<Option<f64>, TerrainReadError> {
        if x0 >= self.plan.width
            || x1 >= self.plan.width
            || y0 >= self.plan.height
            || y1 >= self.plan.height
        {
            return Err(TerrainReadError::InvalidRequest(
                "pixel outside TIFF".into(),
            ));
        }
        let (cw, ch) = self.block_dimensions();
        if x0 / cw == x1 / cw && y0 / ch == y1 / ch {
            let active = crate::engine::download_tracker::current_task_active;
            let index = (y0 / ch) * self.plan.chunks_across + x0 / cw;
            let interpolate = |block: &Block| {
                accumulate(
                    [
                        block.pixel(x0 % cw, y0 % ch),
                        block.pixel(x1 % cw, y0 % ch),
                        block.pixel(x0 % cw, y1 % ch),
                        block.pixel(x1 % cw, y1 % ch),
                    ],
                    xf,
                    yf,
                )
            };
            return match profile {
                Some(profile) => profile.get(self, index, &active).map(interpolate),
                None => self.block(index, &active).map(|block| interpolate(&block)),
            };
        }
        if let Some(profile) = profile {
            // A seam can require four blocks. Their leases are scoped to this
            // sample, so release the previous one before these reads.
            profile.0 = None;
        }
        let mut values = [0.0; 4];
        let mut pinned: Vec<(usize, Arc<Block>)> = Vec::with_capacity(4);
        let mut pending = false;
        for (i, (x, y)) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
            .into_iter()
            .enumerate()
        {
            if x >= self.plan.width || y >= self.plan.height {
                return Err(TerrainReadError::InvalidRequest(
                    "pixel outside TIFF".into(),
                ));
            }
            let cx = x / self.plan.chunk_width;
            let cy = y / self.plan.chunk_height;
            let index = cy * self.plan.chunks_across + cx;
            let b = if let Some((_, b)) = pinned.iter().find(|(id, _)| *id == index) {
                Arc::clone(b)
            } else {
                match self.block(index, &|| {
                    crate::engine::download_tracker::current_task_active()
                }) {
                    Ok(b) => {
                        pinned.push((index, Arc::clone(&b)));
                        b
                    }
                    Err(TerrainReadError::Pending) => {
                        pending = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            };
            values[i] = b.pixel(x % self.plan.chunk_width, y % self.plan.chunk_height);
        }
        if pending {
            return Err(TerrainReadError::Pending);
        }
        Ok(accumulate(values, xf, yf))
    }

    pub(super) fn validate_initial(self: &Arc<Self>) -> Result<(), TerrainReadError> {
        let mid =
            (self.plan.chunks_down / 2) * self.plan.chunks_across + self.plan.chunks_across / 2;
        self.block(mid, &|| true).map(|_| ())
    }

    pub fn has_any_valid_data(self: &Arc<Self>) -> bool {
        // Unknown/read-error blocks must not turn into a persistent whole-source NoData marker.
        {
            let cache = if crate::engine::terrain::is_main_thread() {
                let Ok(cache) = self.cache.try_lock() else {
                    return true;
                };
                cache
            } else {
                self.cache.lock().unwrap_or_else(|e| e.into_inner())
            };
            if cache
                .ready
                .values()
                .any(|b| !matches!(b.data, BlockData::AllNoData))
            {
                return true;
            }
            if cache.ready.len() == self.plan.chunks_across * self.plan.chunks_down {
                return false;
            }
        }
        for index in 0..self.plan.chunks_across * self.plan.chunks_down {
            match self.block(index, &|| {
                crate::engine::download_tracker::current_task_active()
            }) {
                Ok(block) if matches!(block.data, BlockData::AllNoData) => {}
                _ => return true,
            }
        }
        false
    }

    pub fn region_complete(self: &Arc<Self>, w: PixelWindow, active: &impl Fn() -> bool) -> bool {
        if w.x_start >= w.x_end
            || w.y_start >= w.y_end
            || w.x_end > self.plan.width
            || w.y_end > self.plan.height
        {
            return false;
        }
        let (cw, ch) = self.block_dimensions();
        for cy in w.y_start / ch..=(w.y_end - 1) / ch {
            for cx in w.x_start / cw..=(w.x_end - 1) / cw {
                if !active() {
                    return false;
                }
                let Ok(block) = self.block(cy * self.plan.chunks_across + cx, active) else {
                    return false;
                };
                if block.all_finite {
                    continue;
                }
                // A complete native block (including truncated edge blocks)
                // can use the negative bit too; partial windows must still
                // inspect their own pixels when no-data lies elsewhere.
                if w.x_start <= cx * cw
                    && w.y_start <= cy * ch
                    && w.x_end >= ((cx + 1) * cw).min(self.plan.width)
                    && w.y_end >= ((cy + 1) * ch).min(self.plan.height)
                {
                    return false;
                }
                for y in w.y_start.max(cy * ch)..w.y_end.min((cy + 1) * ch) {
                    if !active() {
                        return false;
                    }
                    for x in w.x_start.max(cx * cw)..w.x_end.min((cx + 1) * cw) {
                        if !block.pixel(x - cx * cw, y - cy * ch).is_finite() {
                            return false;
                        }
                    }
                }
            }
        }
        active()
    }

    /// Decodes every block on the rayon pool and hands each one to `visit` as it arrives, so a
    /// whole-raster reduction (such as a coarse overview) never needs the dense image in memory.
    /// Blocks pass through the normal cache, so cap it with `set_cache_limit` first. Worker-only.
    pub fn visit_blocks(
        self: &Arc<Self>,
        active: &(dyn Fn() -> bool + Sync),
        visit: &(dyn Fn(BlockView<'_>) + Sync),
    ) -> Result<(), TerrainReadError> {
        use rayon::prelude::*;
        if crate::engine::terrain::is_main_thread() {
            return Err(TerrainReadError::UnsupportedThread);
        }
        let (cw, ch) = self.block_dimensions();
        let across = self.plan.chunks_across;
        (0..across * self.plan.chunks_down)
            .into_par_iter()
            .try_for_each(|index| {
                let block = self.block(index, active)?;
                let (cx, cy) = (index % across, index / across);
                visit(BlockView {
                    x0: cx * cw,
                    y0: cy * ch,
                    cols: block.width,
                    rows: (self.plan.height - cy * ch).min(ch),
                    block: &block,
                });
                Ok(())
            })
    }

    pub fn materialize_pixels(self: &Arc<Self>) -> Result<Vec<f32>, TerrainReadError> {
        if crate::engine::terrain::is_main_thread() {
            return Err(TerrainReadError::UnsupportedThread);
        }
        let n = self.plan.width * self.plan.height;
        let mut out = Vec::new();
        out.try_reserve_exact(n)
            .map_err(|e| TerrainReadError::Io(e.to_string()))?;
        out.resize(n, f32::NAN);
        let (cw, ch) = self.block_dimensions();
        for cy in 0..self.plan.chunks_down {
            for cx in 0..self.plan.chunks_across {
                let block = self.block(cy * self.plan.chunks_across + cx, &|| {
                    crate::engine::download_tracker::current_task_active()
                })?;
                for y in cy * ch..((cy + 1) * ch).min(self.plan.height) {
                    for x in cx * cw..((cx + 1) * cw).min(self.plan.width) {
                        out[y * self.plan.width + x] = block.pixel(x - cx * cw, y - cy * ch);
                    }
                }
            }
        }
        Ok(out)
    }
}

fn accumulate(values: [f32; 4], xf: f64, yf: f64) -> Option<f64> {
    let weights = [
        (1.0 - xf) * (1.0 - yf),
        xf * (1.0 - yf),
        (1.0 - xf) * yf,
        xf * yf,
    ];
    let mut total = 0.0;
    let mut sum = 0.0;
    for (z, w) in values.into_iter().zip(weights) {
        if z.is_finite() {
            sum += z as f64 * w;
            total += w;
        }
    }
    (total > 0.0).then_some(sum / total)
}
