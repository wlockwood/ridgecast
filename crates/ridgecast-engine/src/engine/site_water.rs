//! Conservative eligibility: a known all-water bounding rectangle proves that
//! its enclosed candidate hex is water. Unknown or mixed rectangles stay in.
use super::landcover::{LandCoverClass, LandCoverTile};
use super::terrain::RasterBounds;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

const BLOCK_PIXELS: usize = 64;
const INDEX_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// Prefix counts of blocks containing any land, NoData, or unavailable pixels.
/// The source raster stays shared; only mixed perimeter blocks need pixel reads.
///
/// `non_water` is a summed-area table over `BLOCK_PIXELS`-square blocks with a leading zero
/// row and column, so it is `(columns + 1)` wide (`stride`) and `(rows + 1)` tall.
pub(super) struct WaterTileIndex {
    stride: usize,
    non_water: Vec<u32>,
}

/// `tile` is weak so a cache entry never keeps a land-cover tile alive; it also lets `prepare`
/// detect a stale entry whose tile address was reused by a different allocation.
struct CachedIndex {
    tile: Weak<LandCoverTile>,
    index: Arc<WaterTileIndex>,
    bytes: usize,
}

/// LRU of per-tile indexes keyed by tile pointer, bounded to `INDEX_BUDGET_BYTES` in total.
pub(super) struct WaterIndexCache {
    entries: lru::LruCache<usize, CachedIndex>,
    bytes: usize,
}

impl Default for WaterIndexCache {
    fn default() -> Self {
        Self {
            entries: lru::LruCache::unbounded(),
            bytes: 0,
        }
    }
}

impl WaterIndexCache {
    /// Returns the (possibly cached) index for `tile`, building it on a miss. `None` means the
    /// scan was cancelled (`cancel` no longer equals `expected`), the tile is empty, or its
    /// index would exceed the budget. The mutex is not held while building. An index larger
    /// than the whole budget is returned but not cached.
    pub fn prepare(
        cache: &Mutex<Self>,
        tile: &Arc<LandCoverTile>,
        cancel: &AtomicU64,
        expected: u64,
    ) -> Option<Arc<WaterTileIndex>> {
        if cancel.load(Ordering::Relaxed) != expected {
            return None;
        }
        let key = Arc::as_ptr(tile) as usize;
        if let Some(entry) = cache.lock().ok()?.entries.get(&key)
            && entry
                .tile
                .upgrade()
                .is_some_and(|cached| Arc::ptr_eq(&cached, tile))
        {
            return Some(entry.index.clone());
        }
        let index = Arc::new(WaterTileIndex::build(tile, cancel, expected)?);
        let bytes =
            index.non_water.len() * std::mem::size_of::<u32>() + std::mem::size_of::<CachedIndex>();
        if cancel.load(Ordering::Relaxed) != expected {
            return None;
        }
        if bytes > INDEX_BUDGET_BYTES {
            return Some(index);
        }
        let mut cache = cache.lock().ok()?;
        if let Some(previous) = cache.entries.pop(&key) {
            cache.bytes -= previous.bytes;
        }
        while cache.bytes.saturating_add(bytes) > INDEX_BUDGET_BYTES {
            let Some((_, evicted)) = cache.entries.pop_lru() else {
                break;
            };
            cache.bytes -= evicted.bytes;
        }
        cache.entries.put(
            key,
            CachedIndex {
                tile: Arc::downgrade(tile),
                index: index.clone(),
                bytes,
            },
        );
        cache.bytes += bytes;
        Some(index)
    }
}

impl WaterTileIndex {
    fn build(tile: &LandCoverTile, cancel: &AtomicU64, expected: u64) -> Option<Self> {
        let width = tile.width as usize;
        let height = tile.height as usize;
        if width == 0 || height == 0 {
            return None;
        }
        let columns = width.div_ceil(BLOCK_PIXELS);
        let rows = height.div_ceil(BLOCK_PIXELS);
        let stride = columns.checked_add(1)?;
        let samples = stride.checked_mul(rows.checked_add(1)?)?;
        if samples.checked_mul(std::mem::size_of::<u32>())? > INDEX_BUDGET_BYTES {
            return None;
        }
        let mut non_water = vec![0u32; samples];
        for by in 0..rows {
            for bx in 0..columns {
                if cancel.load(Ordering::Relaxed) != expected {
                    return None;
                }
                let x0 = bx * BLOCK_PIXELS;
                let x1 = (x0 + BLOCK_PIXELS).min(width);
                let y0 = by * BLOCK_PIXELS;
                let y1 = (y0 + BLOCK_PIXELS).min(height);
                let water = (y0..y1).all(|y| {
                    tile.data
                        .get(y * width + x0..y * width + x1)
                        .is_some_and(|pixels| {
                            pixels
                                .iter()
                                .all(|&value| value == LandCoverClass::OpenWater as u8)
                        })
                });
                let offset = (by + 1) * stride + bx + 1;
                // Standard summed-area recurrence (inclusion-exclusion).
                non_water[offset] =
                    u32::from(!water) + non_water[offset - stride] + non_water[offset - 1]
                        - non_water[offset - stride - 1];
            }
        }
        Some(Self { stride, non_water })
    }

    /// Number of non-water blocks in block columns `x0..x1` and rows `y0..y1` (end-exclusive).
    fn count(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> u32 {
        self.non_water[y1 * self.stride + x1] + self.non_water[y0 * self.stride + x0]
            - self.non_water[y0 * self.stride + x1]
            - self.non_water[y1 * self.stride + x0]
    }

    /// True only when every pixel under `bounds` is open water. Whole interior blocks are
    /// answered from the index; only mixed perimeter blocks read pixels. Returns false (stay
    /// eligible) for bounds outside the tile or on cancellation.
    pub fn fully_water(
        &self,
        tile: &LandCoverTile,
        bounds: RasterBounds,
        cancel: &AtomicU64,
        expected: u64,
    ) -> bool {
        let Some((x0, y0, x1, y1)) = pixel_bounds(tile, bounds) else {
            return false;
        };
        if cancel.load(Ordering::Relaxed) != expected {
            return false;
        }
        let bx0 = x0 / BLOCK_PIXELS;
        let by0 = y0 / BLOCK_PIXELS;
        let bx1 = x1 / BLOCK_PIXELS;
        let by1 = y1 / BLOCK_PIXELS;
        if self.count(bx0, by0, bx1 + 1, by1 + 1) == 0 {
            return true;
        }
        // Every block strictly inside the perimeter is wholly inside the footprint.
        if bx1 > bx0 + 1 && by1 > by0 + 1 && self.count(bx0 + 1, by0 + 1, bx1, by1) != 0 {
            return false;
        }
        for by in by0..=by1 {
            if cancel.load(Ordering::Relaxed) != expected {
                return false;
            }
            if by == by0 || by == by1 {
                for bx in bx0..=bx1 {
                    if !self.boundary_water(tile, (bx, by), (x0, y0, x1, y1)) {
                        return false;
                    }
                }
            } else {
                if !self.boundary_water(tile, (bx0, by), (x0, y0, x1, y1)) {
                    return false;
                }
                if bx1 != bx0 && !self.boundary_water(tile, (bx1, by), (x0, y0, x1, y1)) {
                    return false;
                }
            }
        }
        true
    }

    /// Checks the part of `block` that overlaps the inclusive pixel rectangle `pixels`.
    fn boundary_water(
        &self,
        tile: &LandCoverTile,
        block: (usize, usize),
        pixels: (usize, usize, usize, usize),
    ) -> bool {
        let (bx, by) = block;
        if self.count(bx, by, bx + 1, by + 1) == 0 {
            return true;
        }
        let (x0, y0, x1, y1) = pixels;
        let left = x0.max(bx * BLOCK_PIXELS);
        let right = x1.min((bx + 1) * BLOCK_PIXELS - 1);
        let top = y0.max(by * BLOCK_PIXELS);
        let bottom = y1.min((by + 1) * BLOCK_PIXELS - 1);
        let width = tile.width as usize;
        (top..=bottom).all(|y| {
            tile.data
                .get(y * width + left..y * width + right + 1)
                .is_some_and(|row| {
                    row.iter()
                        .all(|&pixel| pixel == LandCoverClass::OpenWater as u8)
                })
        })
    }
}

/// Inclusive pixel rectangle `(x0, y0, x1, y1)` covering `bounds`, with row 0 at the tile's
/// north edge. `None` if the tile or bounds are degenerate or not inside the tile; the
/// outward-rounded edges make the rectangle a superset, which keeps the water test conservative.
fn pixel_bounds(
    tile: &LandCoverTile,
    bounds: RasterBounds,
) -> Option<(usize, usize, usize, usize)> {
    if tile.width == 0
        || tile.height == 0
        || ![
            tile.min_lon,
            tile.max_lon,
            tile.min_lat,
            tile.max_lat,
            bounds.west,
            bounds.east,
            bounds.south,
            bounds.north,
        ]
        .iter()
        .all(|v| v.is_finite())
        || tile.max_lon <= tile.min_lon
        || tile.max_lat <= tile.min_lat
        || bounds.west > bounds.east
        || bounds.south > bounds.north
        || !tile.contains(bounds.south, bounds.west)
        || !tile.contains(bounds.north, bounds.east)
    {
        return None;
    }
    let col = |lon: f64| {
        (((lon - tile.min_lon) / (tile.max_lon - tile.min_lon) * f64::from(tile.width))
            .floor()
            .max(0.0) as usize)
            .min(tile.width as usize - 1)
    };
    let row = |lat: f64| {
        (((tile.max_lat - lat) / (tile.max_lat - tile.min_lat) * f64::from(tile.height))
            .floor()
            .max(0.0) as usize)
            .min(tile.height as usize - 1)
    };
    Some((
        col(bounds.west),
        row(bounds.north),
        col(bounds.east),
        row(bounds.south),
    ))
}

/// Index-free variant of `WaterTileIndex::fully_water` that scans every pixel under `bounds`;
/// false on cancellation or when the bounds are not inside the tile.
pub(super) fn fully_water(
    tile: &LandCoverTile,
    bounds: RasterBounds,
    cancellation: Option<(&AtomicU64, u64)>,
) -> bool {
    let Some((x0, y0, x1, y1)) = pixel_bounds(tile, bounds) else {
        return false;
    };
    for y in y0..=y1 {
        if cancellation.is_some_and(|(flag, version)| flag.load(Ordering::Relaxed) != version) {
            return false;
        }
        for x in x0..=x1 {
            if tile.data.get(y * tile.width as usize + x).copied()
                != Some(LandCoverClass::OpenWater as u8)
            {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bounds() -> RasterBounds {
        RasterBounds {
            west: 0.1,
            east: 0.9,
            south: 0.1,
            north: 0.9,
        }
    }
    fn tile() -> LandCoverTile {
        LandCoverTile {
            id: "fixture".into(),
            min_lon: 0.0,
            max_lon: 1.0,
            min_lat: 0.0,
            max_lat: 1.0,
            width: 3,
            height: 3,
            data: vec![11; 9],
        }
    }
    #[test]
    fn water_requires_every_intersected_pixel_to_be_known_water() {
        let mut raster = tile();
        assert!(fully_water(&raster, bounds(), None));
        raster.data[4] = 21; // An island, even with all-water corners.
        assert!(!fully_water(&raster, bounds(), None));
        raster.data[4] = 0;
        assert!(!fully_water(&raster, bounds(), None));
        raster.data.clear();
        assert!(!fully_water(&raster, bounds(), None));
    }
    #[test]
    fn unknown_extent_and_cancellation_preserve_candidates() {
        let mut outside = bounds();
        outside.east = 1.1;
        assert!(!fully_water(&tile(), outside, None));
        let flag = AtomicU64::new(2);
        assert!(!fully_water(&tile(), bounds(), Some((&flag, 1))));
    }
}
