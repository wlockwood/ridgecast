//! Coarse (about 100 m) overviews of the 1° 10 m terrain tiles, for the zoomed-out map overlay.
//!
//! A decoded 10 m tile is ~467 MB, and a continental-scale view touches dozens of them, so
//! drawing the overlay from full-resolution data costs tens of GiB and tens of seconds of
//! decoding. At that scale a screen pixel spans many source pixels anyway. An overview is a
//! derived, rebuildable cache: each 1° tile is reduced once, stream-decoded block by block so
//! the dense image never exists in memory, then stored as a small file (about 4.7 MB) next to
//! the source and kept in a bounded in-memory LRU.
//!
//! Each cell is the mean of the 10 m pixels it covers, followed by a light unsharp mask on the
//! heights so ridgelines keep the local contrast that plain averaging flattens.

use super::{MinElevationGrid, RasterBounds, TerrainStorage, TerrainTile, geotiff};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

const LOG_LABEL: &str = "Terrain overview";
/// Cells per axis in a 1° overview: 10812 source pixels / 10 is 1080 (about 103 m at 47°N).
pub(crate) const CELLS: usize = 1080;
/// Bump to discard and rebuild stored overviews when the reduction changes.
const FORMAT_VERSION_V1: u32 = 1;
const FORMAT_VERSION_V2: u32 = 2;
const FORMAT_VERSION: u32 = 3;
const MAGIC: [u8; 4] = *b"RCOV";
const HEADER_BYTES_V1: usize = 32;
const HEADER_BYTES_V2: usize = 40;
const HEADER_BYTES_V3: usize = 44;
const MIN_GRID_SIDE: usize = 180;
const FLAG_COMPLETE_NO_NODATA: u32 = 1;
/// Resident overviews (4.7 MB each); the least recently used beyond this are dropped.
const MAX_RESIDENT: usize = 128;
/// Concurrent builds; each streams blocks, so this bounds decode threads rather than memory.
const MAX_WORKERS: usize = 2;
/// Block-cache cap for the private raster a build streams through.
const BUILD_BLOCK_CACHE_BYTES: usize = 32 * 1024 * 1024;
const SHARPEN_SIGMA: f32 = 1.0;
const SHARPEN_AMOUNT: f32 = 0.5;
const NO_CELL: u32 = u32::MAX;

/// Size and modification time of the source tile an overview was built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SourceStamp {
    len: u64,
    secs: u64,
    nanos: u32,
}

impl SourceStamp {
    pub(super) fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        let since_epoch = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            len: metadata.len(),
            secs: since_epoch.as_secs(),
            nanos: since_epoch.subsec_nanos(),
        })
    }
}

/// Result of asking for a tile's overview.
#[derive(Clone)]
pub(crate) enum OverviewLookup {
    Ready(Arc<TerrainTile>),
    /// Queued or being built; the data version advances when it lands.
    Pending,
    /// No source tile on disk, no usable data in it, or it could not be read.
    Unavailable,
}

struct Job {
    key: (i32, i32),
    source: PathBuf,
    stamp: SourceStamp,
}

struct Entry {
    stamp: SourceStamp,
    /// `None` for a source tile that holds no elevations at all.
    tile: Option<Arc<TerrainTile>>,
    /// Exact minimum pixel elevation across the 1° tile when complete (no NoData holes).
    exact_min: Option<f64>,
    /// Coarse min-pooled grid (`~180x180`) with 1-pixel bilinear halo for mid-path bounds.
    min_grid: Option<Arc<MinElevationGrid>>,
    last_use: u64,
}

pub(super) struct OverviewData {
    pub(super) cells: Vec<f32>,
    pub(super) exact_min: Option<f32>,
    pub(super) complete: bool,
    pub(super) min_grid: Option<MinElevationGrid>,
}

struct StoredOverview {
    cells: Vec<f32>,
    exact_min: Option<f32>,
    complete: bool,
    min_grid: Option<MinElevationGrid>,
}

struct LoadedOverview {
    tile: Arc<TerrainTile>,
    exact_min: Option<f64>,
    min_grid: Option<Arc<MinElevationGrid>>,
}

#[derive(Default)]
struct State {
    ready: HashMap<(i32, i32), Entry>,
    failed: HashMap<(i32, i32), SourceStamp>,
    queue: VecDeque<Job>,
    queued: HashSet<(i32, i32)>,
    workers: usize,
    clock: u64,
}

/// Overviews for one terrain source, rooted at `dir`.
pub(super) struct OverviewStore {
    dir: PathBuf,
    state: Mutex<State>,
    generation: AtomicU64,
}

impl OverviewStore {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            state: Mutex::new(State::default()),
            generation: AtomicU64::new(0),
        }
    }

    /// Advances whenever an overview becomes available, so overlays re-render.
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Cache-only lookup of the exact 1° tile minimum elevation, never decoding the 4.7 MB
    /// overview body or spawning background work. Returns `None` if no complete v2 overview
    /// matches the source file's current stamp.
    pub(super) fn exact_min_cached(&self, key: (i32, i32), source: &Path) -> Option<f64> {
        let stamp = SourceStamp::of(source)?;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.ready.get(&key)
                && entry.stamp == stamp
            {
                return entry.exact_min;
            }
        }
        let path = self.file_for(source)?;
        read_header_exact_min(&path, stamp)
    }

    /// Cache-only lookup of the v3 coarse min-pooled grid (~129 KB trailer), never reading
    /// the 4.7 MB sharpened body or spawning background work.
    pub(super) fn min_grid_cached(
        &self,
        key: (i32, i32),
        source: &Path,
    ) -> Option<Arc<MinElevationGrid>> {
        let stamp = SourceStamp::of(source)?;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = state.ready.get(&key)
                && entry.stamp == stamp
            {
                return entry.min_grid.clone();
            }
        }
        let path = self.file_for(source)?;
        read_v3_min_grid(&path, key, stamp).map(Arc::new)
    }

    /// Never blocks on I/O beyond one `stat`: loading from disk and building both run on a
    /// worker thread.
    pub(super) fn lookup(self: &Arc<Self>, key: (i32, i32), source: &Path) -> OverviewLookup {
        let Some(stamp) = SourceStamp::of(source) else {
            return OverviewLookup::Unavailable;
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clock += 1;
        let clock = state.clock;
        if let Some(entry) = state.ready.get_mut(&key) {
            if entry.stamp == stamp {
                entry.last_use = clock;
                return match &entry.tile {
                    Some(tile) => OverviewLookup::Ready(tile.clone()),
                    None => OverviewLookup::Unavailable,
                };
            }
            state.ready.remove(&key);
        }
        if state.failed.get(&key) == Some(&stamp) {
            return OverviewLookup::Unavailable;
        }
        if state.queued.insert(key) {
            state.queue.push_back(Job {
                key,
                source: source.to_path_buf(),
                stamp,
            });
        }
        if state.workers < MAX_WORKERS {
            state.workers += 1;
            let this = self.clone();
            let spawned = std::thread::Builder::new()
                .name("terrain-overview".into())
                .spawn(move || this.work());
            if spawned.is_err() {
                state.workers -= 1;
            }
        }
        OverviewLookup::Pending
    }

    fn work(self: Arc<Self>) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.queue.pop_front() {
                    Some(job) => job,
                    None => {
                        state.workers -= 1;
                        return;
                    }
                }
            };
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.load_or_build(&job)))
                    .unwrap_or(Err(()));
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.queued.remove(&job.key);
            state.clock += 1;
            let clock = state.clock;
            match outcome {
                Ok(loaded) => {
                    let (tile, exact_min, min_grid) = match loaded {
                        Some(loaded) => (Some(loaded.tile), loaded.exact_min, loaded.min_grid),
                        None => (None, None, None),
                    };
                    state.ready.insert(
                        job.key,
                        Entry {
                            stamp: job.stamp,
                            tile,
                            exact_min,
                            min_grid,
                            last_use: clock,
                        },
                    );
                    while state.ready.len() > MAX_RESIDENT {
                        let Some(oldest) = state
                            .ready
                            .iter()
                            .min_by_key(|(_, entry)| entry.last_use)
                            .map(|(key, _)| *key)
                        else {
                            break;
                        };
                        state.ready.remove(&oldest);
                    }
                }
                Err(()) => {
                    state.failed.insert(job.key, job.stamp);
                }
            }
            drop(state);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn file_for(&self, source: &Path) -> Option<PathBuf> {
        let name = source.file_stem()?.to_string_lossy().into_owned();
        Some(self.dir.join(format!("{name}.ovr")))
    }

    /// `Ok(None)` is a tile with no elevations; `Err` is a read failure worth remembering.
    fn load_or_build(&self, job: &Job) -> Result<Option<LoadedOverview>, ()> {
        let stored = self.file_for(&job.source);
        if let Some(path) = &stored
            && let Some(loaded) = read_file(path, job.key, job.stamp)
        {
            crate::engine::disk_cache::touch(path);
            let exact_min = loaded
                .complete
                .then_some(loaded.exact_min)
                .flatten()
                .filter(|v| v.is_finite())
                .map(f64::from);
            return Ok(Some(LoadedOverview {
                tile: Arc::new(cell_tile(job.key, loaded.cells)),
                exact_min,
                min_grid: loaded.min_grid.map(Arc::new),
            }));
        }
        let nominal = RasterBounds {
            west: job.key.0 as f64,
            south: job.key.1 as f64,
            east: job.key.0 as f64 + 1.0,
            north: job.key.1 as f64 + 1.0,
        };
        let started = std::time::Instant::now();
        let source = geotiff::load_geotiff_tile(&job.source, nominal, LOG_LABEL).ok_or(())?;
        // The file may have been replaced since the stamp was taken; building from the new
        // one under the old stamp just means one extra rebuild later.
        let Some(data) = build_cells(&source, job.key, CELLS)? else {
            return Ok(None);
        };
        if let Some(path) = &stored {
            write_file(path, job.stamp, &data);
        }
        let exact_min = data
            .complete
            .then_some(data.exact_min)
            .flatten()
            .filter(|v| v.is_finite())
            .map(f64::from);
        eprintln!(
            "[{LOG_LABEL}] built {:?} in {:.1}s",
            job.source.file_name().unwrap_or_default(),
            started.elapsed().as_secs_f64()
        );
        Ok(Some(LoadedOverview {
            tile: Arc::new(cell_tile(job.key, data.cells)),
            exact_min,
            min_grid: data.min_grid.map(Arc::new),
        }))
    }
}

fn cell_tile(key: (i32, i32), cells: Vec<f32>) -> TerrainTile {
    let side = (cells.len() as f64).sqrt() as usize;
    TerrainTile::from_dense(
        RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        },
        side,
        side,
        cells,
    )
}

/// Reduces a source tile to `cells`x`cells` mean heights, sharpened, and captures exact cell
/// minimum/completeness when the source covers the full 1° cell with finite pixels. `Ok(None)`
/// when no pixel holds an elevation; `Err` when the source cannot be decoded.
pub(super) fn build_cells(
    source: &TerrainTile,
    key: (i32, i32),
    cells: usize,
) -> Result<Option<OverviewData>, ()> {
    if source.width == 0 || source.height == 0 || cells == 0 {
        return Err(());
    }
    let step_x = source.bounds.width_degrees() / source.width as f64;
    let step_y = source.bounds.height_degrees() / source.height as f64;
    if !(step_x > 0.0 && step_y > 0.0) {
        return Err(());
    }
    let cols: Vec<u32> = (0..source.width)
        .map(|x| {
            let lon = source.bounds.west + (x as f64 + 0.5) * step_x;
            let cell = ((lon - key.0 as f64) * cells as f64).floor();
            if (0.0..cells as f64).contains(&cell) {
                cell as u32
            } else {
                NO_CELL
            }
        })
        .collect();
    // Rows run south, so cell 0 is the northern row of the 1° cell.
    let rows: Vec<u32> = (0..source.height)
        .map(|y| {
            let lat = source.bounds.north - (y as f64 + 0.5) * step_y;
            let cell = ((key.1 as f64 + 1.0 - lat) * cells as f64).floor();
            if (0.0..cells as f64).contains(&cell) {
                cell as u32
            } else {
                NO_CELL
            }
        })
        .collect();

    let expected_x = cols.iter().filter(|c| **c != NO_CELL).count();
    let expected_y = rows.iter().filter(|r| **r != NO_CELL).count();
    let covers_full_cell = source.bounds.west <= key.0 as f64 + 1e-6
        && source.bounds.east >= key.0 as f64 + 1.0 - 1e-6
        && source.bounds.south <= key.1 as f64 + 1e-6
        && source.bounds.north >= key.1 as f64 + 1.0 - 1e-6;
    let min_side = cells.clamp(1, MIN_GRID_SIDE);
    let min_col_ranges: Vec<Option<(usize, usize)>> = (0..source.width)
        .map(|x| {
            let lon_px = source.bounds.west + (x as f64 + 0.5) * step_x;
            let left = lon_px - step_x - key.0 as f64 - 1e-9;
            let right = lon_px + step_x - key.0 as f64 + 1e-9;
            if right < 0.0 || left > 1.0 {
                None
            } else {
                let lo = (left * min_side as f64)
                    .floor()
                    .clamp(0.0, (min_side - 1) as f64) as usize;
                let hi = (right * min_side as f64)
                    .floor()
                    .clamp(0.0, (min_side - 1) as f64) as usize;
                Some((lo, hi.max(lo)))
            }
        })
        .collect();
    let min_row_ranges: Vec<Option<(usize, usize)>> = (0..source.height)
        .map(|y| {
            let lat_px = source.bounds.north - (y as f64 + 0.5) * step_y;
            let top = (key.1 as f64 + 1.0) - (lat_px + step_y) - 1e-9;
            let bottom = (key.1 as f64 + 1.0) - (lat_px - step_y) + 1e-9;
            if bottom < 0.0 || top > 1.0 {
                None
            } else {
                let lo = (top * min_side as f64)
                    .floor()
                    .clamp(0.0, (min_side - 1) as f64) as usize;
                let hi = (bottom * min_side as f64)
                    .floor()
                    .clamp(0.0, (min_side - 1) as f64) as usize;
                Some((lo, hi.max(lo)))
            }
        })
        .collect();

    #[derive(Clone, Copy)]
    struct MinCell {
        min_z: f32,
        count: u32,
        saw_nodata: bool,
    }
    impl Default for MinCell {
        fn default() -> Self {
            Self {
                min_z: f32::INFINITY,
                count: 0,
                saw_nodata: false,
            }
        }
    }

    struct Accum {
        cells: Vec<(f64, u32)>,
        exact_min: f32,
        valid_pixels: usize,
        saw_nodata: bool,
        min_cells: Vec<MinCell>,
    }
    let sums = Mutex::new(Accum {
        cells: vec![(0.0f64, 0u32); cells * cells],
        exact_min: f32::INFINITY,
        valid_pixels: 0,
        saw_nodata: false,
        min_cells: if covers_full_cell {
            vec![MinCell::default(); min_side * min_side]
        } else {
            Vec::new()
        },
    });
    let fold =
        |x0: usize, y0: usize, width: usize, height: usize, pixel: &dyn Fn(usize, usize) -> f32| {
            let col_cells = &cols[x0..x0 + width];
            let row_cells = &rows[y0..y0 + height];
            let col_min_r = &min_col_ranges[x0..x0 + width];
            let row_min_r = &min_row_ranges[y0..y0 + height];
            let mut block_mins = if covers_full_cell {
                let valid_mc0 = col_min_r.iter().flatten().map(|r| r.0).min();
                let valid_mc1 = col_min_r.iter().flatten().map(|r| r.1).max();
                let valid_mr0 = row_min_r.iter().flatten().map(|r| r.0).min();
                let valid_mr1 = row_min_r.iter().flatten().map(|r| r.1).max();
                if let (Some(mc0), Some(mc1), Some(mr0), Some(mr1)) =
                    (valid_mc0, valid_mc1, valid_mr0, valid_mr1)
                {
                    let lw = mc1 - mc0 + 1;
                    let lh = mr1 - mr0 + 1;
                    Some((mc0, mr0, lw, vec![MinCell::default(); lw * lh]))
                } else {
                    None
                }
            } else {
                None
            };

            let valid_cols = || col_cells.iter().copied().filter(|c| *c != NO_CELL);
            let valid_rows = || row_cells.iter().copied().filter(|r| *r != NO_CELL);
            let (local_c, local_w, mut local) =
                if let (Some(c_lo), Some(c_hi), Some(r_lo), Some(r_hi)) = (
                    valid_cols().min(),
                    valid_cols().max(),
                    valid_rows().min(),
                    valid_rows().max(),
                ) {
                    let lw = (c_hi - c_lo + 1) as usize;
                    let lh = (r_hi - r_lo + 1) as usize;
                    (Some((c_lo, r_lo)), lw, vec![(0.0f64, 0u32); lw * lh])
                } else {
                    (None, 0, Vec::new())
                };
            let mut local_min = f32::INFINITY;
            let mut local_valid = 0usize;
            let mut local_nodata = false;
            for (y, &row) in row_cells.iter().enumerate() {
                let r_min_range = row_min_r[y];
                let in_mean_row = row != NO_CELL;
                if !in_mean_row && r_min_range.is_none() {
                    continue;
                }
                for (x, &col) in col_cells.iter().enumerate() {
                    let c_min_range = col_min_r[x];
                    let in_mean = in_mean_row && col != NO_CELL;
                    if !in_mean && (r_min_range.is_none() || c_min_range.is_none()) {
                        continue;
                    }
                    let value = pixel(x, y);
                    if in_mean {
                        if value.is_finite() {
                            if let Some((c_lo, r_lo)) = local_c {
                                let base = (row - r_lo) as usize * local_w;
                                let slot = &mut local[base + (col - c_lo) as usize];
                                slot.0 += value as f64;
                                slot.1 += 1;
                            }
                            local_min = local_min.min(value);
                            local_valid += 1;
                        } else {
                            local_nodata = true;
                        }
                    }
                    if let (Some((mc0, mr0, lw, buf)), Some((r0, r1)), Some((c0, c1))) =
                        (&mut block_mins, r_min_range, c_min_range)
                    {
                        for mr in r0..=r1 {
                            let row_off = (mr - *mr0) * *lw;
                            for mc in c0..=c1 {
                                let cell = &mut buf[row_off + (mc - *mc0)];
                                if value.is_finite() {
                                    cell.min_z = cell.min_z.min(value);
                                    cell.count += 1;
                                } else {
                                    cell.saw_nodata = true;
                                }
                            }
                        }
                    }
                }
            }
            let mut acc = sums.lock().unwrap_or_else(|e| e.into_inner());
            acc.exact_min = acc.exact_min.min(local_min);
            acc.valid_pixels += local_valid;
            acc.saw_nodata |= local_nodata;
            if let Some((c_lo, r_lo)) = local_c {
                for (i, (sum, count)) in local.iter().enumerate() {
                    if *count > 0 {
                        let r = r_lo as usize + i / local_w;
                        let c = c_lo as usize + i % local_w;
                        let slot = &mut acc.cells[r * cells + c];
                        slot.0 += sum;
                        slot.1 += count;
                    }
                }
            }
            if let Some((mc0, mr0, lw, buf)) = block_mins {
                for (i, src) in buf.iter().enumerate() {
                    if src.count > 0 || src.saw_nodata {
                        let mr = mr0 + i / lw;
                        let mc = mc0 + i % lw;
                        let dst = &mut acc.min_cells[mr * min_side + mc];
                        dst.min_z = dst.min_z.min(src.min_z);
                        dst.count += src.count;
                        dst.saw_nodata |= src.saw_nodata;
                    }
                }
            }
        };
    match &source.storage {
        TerrainStorage::Dense(data) => {
            if data.len() != source.width * source.height {
                return Err(());
            }
            fold(0, 0, source.width, source.height, &|x, y| {
                data[y * source.width + x]
            });
        }
        TerrainStorage::Tiled(raster) => {
            // This raster is private to the build; keep its block cache small.
            raster.set_automatic_cache(false);
            raster.set_cache_limit(BUILD_BLOCK_CACHE_BYTES);
            raster
                .visit_blocks(&|| true, &|view| {
                    fold(view.x0, view.y0, view.cols, view.rows, &|x, y| {
                        view.pixel(x, y)
                    })
                })
                .map_err(|_| ())?;
        }
    }
    let acc = sums.into_inner().unwrap_or_else(|e| e.into_inner());
    let means: Vec<f32> = acc
        .cells
        .into_iter()
        .map(|(sum, count)| {
            if count > 0 {
                (sum / count as f64) as f32
            } else {
                f32::NAN
            }
        })
        .collect();
    if !means.iter().any(|v| v.is_finite()) {
        return Ok(None);
    }
    let expected_pixels = expected_x.saturating_mul(expected_y);
    let complete = covers_full_cell
        && !acc.saw_nodata
        && expected_pixels > 0
        && acc.valid_pixels == expected_pixels
        && acc.exact_min.is_finite();
    let min_grid = covers_full_cell.then(|| {
        let mins: Vec<f32> = acc
            .min_cells
            .into_iter()
            .map(|cell| {
                if !cell.saw_nodata && cell.count > 0 && cell.min_z.is_finite() {
                    cell.min_z
                } else {
                    f32::NAN
                }
            })
            .collect();
        MinElevationGrid {
            bounds: RasterBounds {
                west: key.0 as f64,
                south: key.1 as f64,
                east: key.0 as f64 + 1.0,
                north: key.1 as f64 + 1.0,
            },
            cols: min_side,
            rows: min_side,
            mins,
        }
    });
    Ok(Some(OverviewData {
        cells: sharpen(&means, cells, SHARPEN_SIGMA, SHARPEN_AMOUNT),
        exact_min: acc.exact_min.is_finite().then_some(acc.exact_min),
        complete,
        min_grid,
    }))
}

/// Unsharp mask on heights: `m + amount * (m - gaussian(m))`. The blur is a normalized
/// convolution, so NoData cells and the grid edge simply drop out of the average.
fn sharpen(means: &[f32], side: usize, sigma: f32, amount: f32) -> Vec<f32> {
    use rayon::prelude::*;
    let radius = (3.0 * sigma).ceil() as isize;
    let kernel: Vec<f32> = (-radius..=radius)
        .map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp())
        .collect();
    let mut across = vec![(0.0f32, 0.0f32); side * side];
    across
        .par_chunks_mut(side)
        .enumerate()
        .for_each(|(r, out)| {
            let row = &means[r * side..(r + 1) * side];
            for (c, slot) in out.iter_mut().enumerate() {
                let (mut num, mut den) = (0.0, 0.0);
                for (k, weight) in kernel.iter().enumerate() {
                    let source = c as isize + k as isize - radius;
                    if (0..side as isize).contains(&source) {
                        let value = row[source as usize];
                        if value.is_finite() {
                            num += weight * value;
                            den += weight;
                        }
                    }
                }
                *slot = (num, den);
            }
        });
    let mut out = vec![f32::NAN; side * side];
    out.par_chunks_mut(side).enumerate().for_each(|(r, row)| {
        for (c, slot) in row.iter_mut().enumerate() {
            let mean = means[r * side + c];
            if !mean.is_finite() {
                continue;
            }
            let (mut num, mut den) = (0.0, 0.0);
            for (k, weight) in kernel.iter().enumerate() {
                let source = r as isize + k as isize - radius;
                if (0..side as isize).contains(&source) {
                    let (n, d) = across[source as usize * side + c];
                    num += weight * n;
                    den += weight * d;
                }
            }
            let blurred = if den > 0.0 { num / den } else { mean };
            *slot = mean + amount * (mean - blurred);
        }
    });
    out
}

fn read_header_exact_min(path: &Path, stamp: SourceStamp) -> Option<f64> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut header = [0u8; HEADER_BYTES_V3];
    let mut header_v2 = [0u8; HEADER_BYTES_V2];
    file.read_exact(&mut header_v2).ok()?;
    header[..HEADER_BYTES_V2].copy_from_slice(&header_v2);
    if header[..4] != MAGIC
        || u64::from_le_bytes(header[12..20].try_into().ok()?) != stamp.len
        || u64::from_le_bytes(header[20..28].try_into().ok()?) != stamp.secs
        || u32::from_le_bytes(header[28..32].try_into().ok()?) != stamp.nanos
    {
        return None;
    }
    let version = u32::from_le_bytes(header[4..8].try_into().ok()?);
    let side = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
    if side == 0 || side > 8192 {
        return None;
    }
    let expected_len = match version {
        FORMAT_VERSION_V2 => HEADER_BYTES_V2 as u64 + (side as u64 * side as u64 * 4),
        FORMAT_VERSION => {
            let mut ext = [0u8; 4];
            file.read_exact(&mut ext).ok()?;
            let min_side = u32::from_le_bytes(ext) as usize;
            if min_side > 512 {
                return None;
            }
            HEADER_BYTES_V3 as u64
                + (side as u64 * side as u64 * 4)
                + (min_side as u64 * min_side as u64 * 4)
        }
        _ => return None,
    };
    if file_len != expected_len {
        return None;
    }
    let exact_min = f32::from_le_bytes(header[32..36].try_into().ok()?);
    let flags = u32::from_le_bytes(header[36..40].try_into().ok()?);
    if (flags & FLAG_COMPLETE_NO_NODATA) != 0 && exact_min.is_finite() {
        Some(f64::from(exact_min))
    } else {
        None
    }
}

fn read_v3_min_grid(path: &Path, key: (i32, i32), stamp: SourceStamp) -> Option<MinElevationGrid> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut header = [0u8; HEADER_BYTES_V3];
    file.read_exact(&mut header).ok()?;
    if header[..4] != MAGIC
        || u32::from_le_bytes(header[4..8].try_into().ok()?) != FORMAT_VERSION
        || u64::from_le_bytes(header[12..20].try_into().ok()?) != stamp.len
        || u64::from_le_bytes(header[20..28].try_into().ok()?) != stamp.secs
        || u32::from_le_bytes(header[28..32].try_into().ok()?) != stamp.nanos
    {
        return None;
    }
    let side = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
    let min_side = u32::from_le_bytes(header[40..44].try_into().ok()?) as usize;
    if side == 0 || side > 8192 || min_side == 0 || min_side > 512 {
        return None;
    }
    let body_bytes = side as u64 * side as u64 * 4;
    let trailer_bytes = min_side * min_side * 4;
    let expected_len = HEADER_BYTES_V3 as u64 + body_bytes + trailer_bytes as u64;
    if file_len != expected_len {
        return None;
    }
    file.seek(SeekFrom::Start(HEADER_BYTES_V3 as u64 + body_bytes))
        .ok()?;
    let mut raw = vec![0u8; trailer_bytes];
    file.read_exact(&mut raw).ok()?;
    let mins: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Some(MinElevationGrid {
        bounds: RasterBounds {
            west: key.0 as f64,
            south: key.1 as f64,
            east: key.0 as f64 + 1.0,
            north: key.1 as f64 + 1.0,
        },
        cols: min_side,
        rows: min_side,
        mins,
    })
}

fn read_file(path: &Path, key: (i32, i32), stamp: SourceStamp) -> Option<StoredOverview> {
    let bytes = std::fs::read(path).ok()?;
    let header = bytes.get(..HEADER_BYTES_V1)?;
    if header[..4] != MAGIC
        || u64::from_le_bytes(header[12..20].try_into().ok()?) != stamp.len
        || u64::from_le_bytes(header[20..28].try_into().ok()?) != stamp.secs
        || u32::from_le_bytes(header[28..32].try_into().ok()?) != stamp.nanos
    {
        return None;
    }
    let version = u32::from_le_bytes(header[4..8].try_into().ok()?);
    let (header_len, exact_min, complete, min_side) = match version {
        FORMAT_VERSION_V1 => (HEADER_BYTES_V1, None, false, 0usize),
        FORMAT_VERSION_V2 => {
            let ext = bytes.get(HEADER_BYTES_V1..HEADER_BYTES_V2)?;
            let min_val = f32::from_le_bytes(ext[0..4].try_into().ok()?);
            let flags = u32::from_le_bytes(ext[4..8].try_into().ok()?);
            let complete = (flags & FLAG_COMPLETE_NO_NODATA) != 0 && min_val.is_finite();
            (
                HEADER_BYTES_V2,
                min_val.is_finite().then_some(min_val),
                complete,
                0usize,
            )
        }
        FORMAT_VERSION => {
            let ext = bytes.get(HEADER_BYTES_V1..HEADER_BYTES_V3)?;
            let min_val = f32::from_le_bytes(ext[0..4].try_into().ok()?);
            let flags = u32::from_le_bytes(ext[4..8].try_into().ok()?);
            let min_side = u32::from_le_bytes(ext[8..12].try_into().ok()?) as usize;
            if min_side > 512 {
                return None;
            }
            let complete = (flags & FLAG_COMPLETE_NO_NODATA) != 0 && min_val.is_finite();
            (
                HEADER_BYTES_V3,
                min_val.is_finite().then_some(min_val),
                complete,
                min_side,
            )
        }
        _ => return None,
    };
    let side = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
    if side == 0 || side > 8192 {
        return None;
    }
    let body_bytes = side * side * 4;
    let trailer_bytes = min_side * min_side * 4;
    let payload = &bytes[header_len..];
    if payload.len() != body_bytes + trailer_bytes {
        return None;
    }
    let body = &payload[..body_bytes];
    let min_grid = (min_side > 0).then(|| {
        let mins = payload[body_bytes..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        MinElevationGrid {
            bounds: RasterBounds {
                west: key.0 as f64,
                south: key.1 as f64,
                east: key.0 as f64 + 1.0,
                north: key.1 as f64 + 1.0,
            },
            cols: min_side,
            rows: min_side,
            mins,
        }
    });
    Some(StoredOverview {
        cells: body
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect(),
        exact_min,
        complete,
        min_grid,
    })
}

/// Best effort: a failed write only means the next session rebuilds.
fn write_file(path: &Path, stamp: SourceStamp, data: &OverviewData) {
    let side = (data.cells.len() as f64).sqrt() as usize;
    let min_side = data
        .min_grid
        .as_ref()
        .filter(|g| g.cols == g.rows && g.mins.len() == g.cols * g.rows)
        .map_or(0, |g| g.cols);
    let mut bytes =
        Vec::with_capacity(HEADER_BYTES_V3 + data.cells.len() * 4 + min_side * min_side * 4);
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(side as u32).to_le_bytes());
    bytes.extend_from_slice(&stamp.len.to_le_bytes());
    bytes.extend_from_slice(&stamp.secs.to_le_bytes());
    bytes.extend_from_slice(&stamp.nanos.to_le_bytes());
    let stored_min = data.exact_min.filter(|v| v.is_finite()).unwrap_or(f32::NAN);
    let flags = if data.complete && stored_min.is_finite() {
        FLAG_COMPLETE_NO_NODATA
    } else {
        0
    };
    bytes.extend_from_slice(&stored_min.to_le_bytes());
    bytes.extend_from_slice(&flags.to_le_bytes());
    bytes.extend_from_slice(&(min_side as u32).to_le_bytes());
    for value in &data.cells {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    if min_side > 0
        && let Some(grid) = &data.min_grid
    {
        for value in &grid.mins {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let temporary = path.with_extension("ovr.tmp");
    if std::fs::write(&temporary, &bytes).is_err() {
        let _ = std::fs::remove_file(&temporary);
        return;
    }
    match std::fs::rename(&temporary, path) {
        Ok(()) => crate::engine::disk_cache::note_file_written(path, bytes.len() as u64),
        Err(_) => {
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

#[cfg(test)]
mod tests;
