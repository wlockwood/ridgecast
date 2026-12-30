#[cfg(test)]
use super::runtime;
use super::{
    DecodedPoint, NODATA, Surface, SurfaceError, SurfaceErrorCode, SurfaceRaster, SurfaceResult,
    compiler, geometry, memory, raster_dimensions,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// Largest ground-return void bridged by directional interpolation. This is
/// wide enough for a warehouse roof but bounded so sparse ground coverage
/// cannot drive interpolation across an arbitrarily large region.
pub(super) const MAX_DTM_GAP_SPAN_M: f64 = 300.0;

/// Gap-fill effort per surface as `(radius_cells, passes)`. A DSM is dense by construction; a
/// ground-only DTM is not.
fn fill_plan(surface: Surface) -> (usize, usize) {
    match surface {
        Surface::Dsm => (2, 1),
        Surface::Dtm => (4, 3),
    }
}

/// Local-frame extent of one decoded node, used to skip whole nodes against
/// whole tiles instead of testing every point against every tile.
fn point_extent(points: &[DecodedPoint]) -> Option<(f64, f64, f64, f64)> {
    let first = points.first()?;
    let mut extent = (first.x, first.x, first.y, first.y);
    for point in points {
        extent.0 = extent.0.min(point.x);
        extent.1 = extent.1.max(point.x);
        extent.2 = extent.2.min(point.y);
        extent.3 = extent.3.max(point.y);
    }
    Some(extent)
}

/// Routes one node's decoded points into every tile that covers them.
///
/// Tiles overlap by design, so a point near a seam lands in more than one; that
/// is what makes the seam invisible, and binning is idempotent — a maximum for
/// a DSM, a minimum for a DTM — so arriving twice changes nothing.
pub(super) fn ingest_into_tiles(pairs: &mut [SurfacePair], points: &[DecodedPoint]) {
    let _timing = compiler::span(compiler::BuildStage::Aggregate, 0, points.len() as u64);
    let Some(extent) = point_extent(points) else {
        return;
    };
    if points.iter().any(|point| point.is_ground())
        && pairs.iter().any(|pair| !pair.has_classified_ground)
    {
        // Classification is an acquisition/request property, not a crop
        // property. A ground return in one tile proves that the candidates
        // retained in every other tile must be discarded.
        for pair in pairs.iter_mut() {
            pair.dtm.data.fill(NODATA);
            for support in &mut pair.support.cells {
                support.clear_ground();
            }
            pair.has_classified_ground = true;
        }
    }
    for pair in pairs.iter_mut() {
        if pair.overlaps(extent) {
            pair.ingest(points);
        }
    }
}

/// Per-cell return tallies, kept only while a crop is being built.
///
/// Two counters per cell: every return that landed in it, and the subset that
/// reached a bare surface. Their ratio is diagnostic return metadata stored in
/// [`geometry::DensityRaster`], and neither counter survives the build — the
/// finished plane is one byte per cell.
///
/// Counters saturate rather than wrap. A cell that has already seen 65,535
/// returns has a density long since settled to more precision than a byte can
/// hold, so refusing to count further changes nothing and cannot corrupt the
/// ratio the way an overflow would.
pub(super) struct OccupancyGrid {
    width: usize,
    height: usize,
    min_x: f64,
    max_y: f64,
    resolution_m: f64,
    pub(super) total: Vec<u16>,
    pub(super) bare: Vec<u16>,
}

impl OccupancyGrid {
    /// Zeroed tallies over the same grid as the surface rasters of that crop.
    fn try_new(
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
        resolution_m: f64,
    ) -> SurfaceResult<Self> {
        let (width, height, cells) = raster_dimensions((min_x, max_x, min_y, max_y), resolution_m)?;
        let mut total = Vec::new();
        let mut bare = Vec::new();
        for counter in [&mut total, &mut bare] {
            counter.try_reserve_exact(cells).map_err(|error| {
                SurfaceError::new(
                    SurfaceErrorCode::SurfaceTooLarge,
                    format!("could not allocate a {width}x{height} return tally: {error}"),
                )
            })?;
            counter.resize(cells, 0);
        }
        Ok(Self {
            width,
            height,
            min_x,
            max_y,
            resolution_m,
            total,
            bare,
        })
    }

    /// Tallies one return. Indexing matches [`SurfaceRaster::update_point`], so
    /// a point lands in the same cell in every plane of a crop.
    #[inline]
    fn update_point(&mut self, point: &DecodedPoint) {
        if point.x < self.min_x || point.y > self.max_y {
            return;
        }
        let col = ((point.x - self.min_x) / self.resolution_m) as usize;
        let row = ((self.max_y - point.y) / self.resolution_m) as usize;
        if col >= self.width || row >= self.height {
            return;
        }
        let index = row * self.width + col;
        self.total[index] = self.total[index].saturating_add(1);
        if point.is_bare_surface() {
            self.bare[index] = self.bare[index].saturating_add(1);
        }
    }

    /// The finished diagnostic return-density plane.
    ///
    /// `classified` gates the whole product. The ratio is meaningless when the
    /// acquisition never labelled a bare surface, so an unclassified crop
    /// yields an all-sentinel plane.
    fn density(&self, classified: bool) -> SurfaceResult<geometry::DensityRaster> {
        let mut percent = Vec::new();
        percent
            .try_reserve_exact(self.total.len())
            .map_err(|e| memory::too_large(e.to_string()))?;
        for index in 0..self.width * self.height {
            let total = self.total[index];
            percent.push(if !classified || total == 0 {
                geometry::DENSITY_NODATA
            } else {
                let bare = f64::from(self.bare[index]).min(f64::from(total));
                geometry::quantize_density(1.0 - bare / f64::from(total))
            });
        }
        Ok(geometry::DensityRaster {
            width: self.width,
            height: self.height,
            // As with the obstruction plane: the grid addresses the crop corner,
            // the raster indexes from the first cell center, half a cell in.
            origin_x: self.min_x + self.resolution_m / 2.0,
            origin_y: self.max_y - self.resolution_m / 2.0,
            resolution_m: self.resolution_m,
            percent,
        })
    }
}

/// A DSM/DTM pair sharing one crop, resolution, and decode pass.
pub struct SurfacePair {
    pub dsm: SurfaceRaster,
    pub dtm: SurfaceRaster,
    pub(super) support: geometry::SupportRaster,
    /// Return tallies behind the diagnostic density plane. Build-time only.
    pub(super) occupancy: OccupancyGrid,
    bounds: (f64, f64, f64, f64),
    /// Whether this crop has shown that the acquisition is classified. Until
    /// the first class-2 return arrives, the minimum of all returns is retained
    /// as the documented ground fallback for unclassified point clouds.
    pub(super) has_classified_ground: bool,
    /// False for supplied raw/edited XYZ pairs: no per-return classification was published.
    pub(super) density_applicable: bool,
}

impl SurfacePair {
    #[cfg(test)]
    pub(crate) fn has_classified_ground(&self) -> bool {
        self.has_classified_ground
    }
    /// Empty pair over `bounds` = `(min_x, max_x, min_y, max_y)` in local-frame metres.
    pub(super) fn try_new(bounds: (f64, f64, f64, f64), resolution_m: f64) -> SurfaceResult<Self> {
        let (min_x, max_x, min_y, max_y) = bounds;
        let (width, height, _) = raster_dimensions(bounds, resolution_m)?;
        Ok(Self {
            dsm: SurfaceRaster::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            dtm: SurfaceRaster::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            support: geometry::SupportRaster::try_new(
                width,
                height,
                min_x + resolution_m / 2.0,
                max_y - resolution_m / 2.0,
                resolution_m,
            )?,
            occupancy: OccupancyGrid::try_new(min_x, max_x, min_y, max_y, resolution_m)?,
            bounds,
            has_classified_ground: false,
            density_applicable: true,
        })
    }

    #[cfg(test)]
    pub(super) fn new(bounds: (f64, f64, f64, f64), resolution_m: f64) -> Self {
        Self::try_new(bounds, resolution_m).expect("test surface dimensions should be valid")
    }

    /// Closed-interval rectangle overlap with this crop's bounds.
    fn overlaps(&self, (min_x, max_x, min_y, max_y): (f64, f64, f64, f64)) -> bool {
        self.bounds.0 <= max_x
            && self.bounds.1 >= min_x
            && self.bounds.2 <= max_y
            && self.bounds.3 >= min_y
    }

    /// Bins points into the DSM, the DTM (class-2 returns only once the acquisition has shown it
    /// is classified, every return before that) and the support/occupancy grids. Returns early,
    /// without an error, when the owning task is canceled; the caller checks cancellation.
    pub(super) fn ingest(&mut self, points: &[DecodedPoint]) {
        for (index, point) in points.iter().enumerate() {
            if index % 4096 == 0 && !crate::engine::download_tracker::current_task_active() {
                return;
            }
            if point.x < self.dsm.min_x || point.y > self.dsm.max_y {
                continue;
            }
            let col = ((point.x - self.dsm.min_x) / self.dsm.resolution_m) as usize;
            let row = ((self.dsm.max_y - point.y) / self.dsm.resolution_m) as usize;
            if col >= self.dsm.width || row >= self.dsm.height {
                continue;
            }
            let evidence = &mut self.support.cells[row * self.dsm.width + col];
            evidence.observe_surface();
            self.dsm
                .update_point(point.x, point.y, point.z, Surface::Dsm);
            if point.is_ground() || !self.has_classified_ground {
                evidence.observe_ground(self.has_classified_ground);
                self.dtm
                    .update_point(point.x, point.y, point.z, Surface::Dtm);
            }
            self.occupancy.update_point(point);
        }
    }

    /// Flags every cell touched by `bounds` as coming from a failed source node, so a hole left
    /// by a node that could not be read is not mistaken for open ground. The box is rounded
    /// outward to whole cells.
    pub(super) fn mark_failed_region(
        &mut self,
        bounds: (f64, f64, f64, f64),
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let (min_x, max_x, min_y, max_y) = bounds;
        if !self.overlaps(bounds) {
            return Ok(());
        }
        let resolution = self.dsm.resolution_m;
        let col0 = ((min_x - self.dsm.min_x) / resolution).floor().max(0.0) as usize;
        let col1 =
            (((max_x - self.dsm.min_x) / resolution).ceil().max(0.0) as usize).min(self.dsm.width);
        let row0 = ((self.dsm.max_y - max_y) / resolution).floor().max(0.0) as usize;
        let row1 =
            (((self.dsm.max_y - min_y) / resolution).ceil().max(0.0) as usize).min(self.dsm.height);
        for row in row0..row1 {
            if cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in col0..col1 {
                self.support.cells[row * self.dsm.width + col].mark_failed_source();
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn finish(self) -> SurfaceResult<Self> {
        runtime::finish_pair(self, &AtomicBool::new(false))
    }

    #[cfg(test)]
    pub(super) fn finish_cpu(self) -> SurfaceResult<Self> {
        self.finish_cpu_cancellable(&AtomicBool::new(false))
    }
    /// CPU finishing: focal-fill both rasters (carrying support evidence), then bridge enclosed
    /// DTM voids up to [`MAX_DTM_GAP_SPAN_M`] by directional interpolation. The GPU path in
    /// `runtime` is the production alternative.
    pub(super) fn finish_cpu_cancellable(mut self, cancel: &AtomicBool) -> SurfaceResult<Self> {
        if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        for (raster, surface) in [(&mut self.dsm, Surface::Dsm), (&mut self.dtm, Surface::Dtm)] {
            let (radius, passes) = fill_plan(surface);
            raster.fill_gaps_with_support_cancellable(
                radius,
                passes,
                Some((&mut self.support, surface)),
                cancel,
            )?;
        }
        let max_span_cells = (MAX_DTM_GAP_SPAN_M / self.dtm.resolution_m).ceil().max(1.0) as usize;
        self.dtm
            .interpolate_enclosed_gaps_with_support_cancellable(
                max_span_cells,
                Some(&mut self.support),
                cancel,
            )?;
        Ok(self)
    }

    /// Quantised height above ground, `max(dsm - dtm, 0)` cell by cell.
    ///
    /// This is the only thing a propagation profile ever asked the pair for, so
    /// it is what gets stored. A cell missing from either raster is unmeasured
    /// in the result: a DSM return with no ground beneath it says nothing about
    /// how tall anything is.
    #[cfg(test)]
    pub fn obstruction(&self) -> geometry::ObstructionRaster {
        self.try_obstruction().expect("valid test raster")
    }

    /// Non-cancellable [`Self::try_obstruction_cancellable`].
    pub fn try_obstruction(&self) -> SurfaceResult<geometry::ObstructionRaster> {
        self.try_obstruction_cancellable(&AtomicBool::new(false))
    }

    /// Height-above-ground plane; see the test-only `obstruction` for semantics. Cancel is
    /// polled every 16 rows.
    pub fn try_obstruction_cancellable(
        &self,
        cancel: &AtomicBool,
    ) -> SurfaceResult<geometry::ObstructionRaster> {
        let mut levels = Vec::new();
        levels
            .try_reserve_exact(self.dsm.data.len())
            .map_err(|e| memory::too_large(e.to_string()))?;
        for row in 0..self.dsm.height {
            if row.is_multiple_of(16) && cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in 0..self.dsm.width {
                levels.push(
                    match (self.dsm.measured(col, row), self.dtm.measured(col, row)) {
                        // A DSM return below the ground beneath it is a small
                        // measurement artefact, not a pit; it reads as open ground,
                        // exactly as the paired-raster subtraction used to.
                        (Some(top), Some(ground)) => {
                            geometry::quantize_obstruction(((top - ground) as f64).max(0.0))
                        }
                        _ => geometry::OBSTRUCTION_NODATA,
                    },
                );
            }
        }
        Ok(geometry::ObstructionRaster {
            width: self.dsm.width,
            height: self.dsm.height,
            // `SurfaceRaster` addresses the crop corner; `ObstructionRaster`
            // indexes from the first cell center, half a cell in.
            origin_x: self.dsm.min_x + self.dsm.resolution_m / 2.0,
            origin_y: self.dsm.max_y - self.dsm.resolution_m / 2.0,
            resolution_m: self.dsm.resolution_m,
            levels,
        })
    }

    /// Diagnostic non-bare return share, cell by cell.
    ///
    /// Deliberately not gap-filled. A cell with no returns has no diagnostic
    /// ratio, and inventing one from neighbours would misrepresent the survey.
    #[cfg(test)]
    pub fn density(&self) -> geometry::DensityRaster {
        self.try_density().expect("valid test raster")
    }

    pub fn try_density(&self) -> SurfaceResult<geometry::DensityRaster> {
        self.occupancy
            .density(self.has_classified_ground && self.density_applicable)
    }

    pub fn support(&self) -> &geometry::SupportRaster {
        &self.support
    }
}

/// One empty [`SurfacePair`] per crop, after checking the whole set fits the memory budget.
pub(super) fn surface_pairs_for_crops(
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
) -> SurfaceResult<Vec<SurfacePair>> {
    memory::WorkingSet::for_crops(crops, resolution_m)?.admit()?;
    let mut pairs = Vec::new();
    pairs
        .try_reserve_exact(crops.len())
        .map_err(|e| memory::too_large(e.to_string()))?;
    for &crop in crops {
        pairs.push(SurfacePair::try_new(crop, resolution_m)?);
    }
    Ok(pairs)
}
