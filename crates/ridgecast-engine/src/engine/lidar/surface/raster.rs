use super::{
    NODATA, Surface, SurfaceError, SurfaceErrorCode, SurfaceResult, compiler, geometry, memory,
};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// Extracted raster surface in memory. `min_x` / `max_y` address the upper-left
/// crop corner. Binning uses half-open cells measured inward from this corner.
#[derive(Clone, Debug)]
pub struct SurfaceRaster {
    pub min_x: f64,
    pub max_y: f64,
    pub width: usize,
    pub height: usize,
    pub resolution_m: f64,
    pub data: Vec<f32>,
}

impl SurfaceRaster {
    /// A `NODATA`-filled raster over the given local-frame crop, in metres. Fails with
    /// `SurfaceTooLarge` rather than aborting when the dimensions or allocation are too big.
    pub(super) fn try_new(
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
        resolution_m: f64,
    ) -> SurfaceResult<Self> {
        let (width, height, cells) = raster_dimensions((min_x, max_x, min_y, max_y), resolution_m)?;
        let mut data = Vec::new();
        data.try_reserve_exact(cells).map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                format!("could not allocate a {width}x{height} LiDAR raster: {error}"),
            )
        })?;
        data.resize(cells, NODATA);
        Ok(Self {
            min_x,
            max_y,
            width,
            height,
            resolution_m,
            data,
        })
    }

    #[cfg(test)]
    pub fn new(min_x: f64, max_x: f64, min_y: f64, max_y: f64, resolution_m: f64) -> Self {
        Self::try_new(min_x, max_x, min_y, max_y, resolution_m)
            .expect("test raster dimensions should be valid")
    }

    /// Row-major index; row 0 is the north (`max_y`) edge. Does not bounds-check.
    #[inline]
    pub fn index(&self, col: usize, row: usize) -> usize {
        row * self.width + col
    }

    /// Cell value, or `None` where nothing was measured.
    #[inline]
    pub(super) fn measured(&self, col: usize, row: usize) -> Option<f32> {
        if col >= self.width || row >= self.height {
            return None;
        }
        let value = self.data[self.index(col, row)];
        (value != NODATA && value.is_finite()).then_some(value)
    }

    /// Averages this raster down by [`geometry::GROUND_DECIMATION`].
    ///
    /// Averaging rather than sampling because a decimated cell stands for the
    /// whole block it covers; taking one corner of an 8x8 block would put a
    /// bump in the ground wherever that corner landed on a ditch or a berm.
    /// Blocks with no measured cell at all stay [`NODATA`].
    #[cfg(test)]
    pub fn decimated(&self) -> Self {
        self.try_decimated().expect("valid test raster")
    }

    /// Non-cancellable [`Self::try_decimated_cancellable`].
    pub fn try_decimated(&self) -> SurfaceResult<Self> {
        self.try_decimated_cancellable(&AtomicBool::new(false))
    }

    /// Block-averages by [`geometry::GROUND_DECIMATION`] (see the test-only `decimated` for
    /// why averaging). Checks `cancel` every 16 output rows.
    pub fn try_decimated_cancellable(&self, cancel: &AtomicBool) -> SurfaceResult<Self> {
        use super::super::geometry::GROUND_DECIMATION as STEP;
        let width = self.width.div_ceil(STEP).max(1);
        let height = self.height.div_ceil(STEP).max(1);
        let mut data = Vec::new();
        data.try_reserve_exact(
            width
                .checked_mul(height)
                .ok_or_else(|| memory::too_large("decimated raster size overflowed"))?,
        )
        .map_err(|e| memory::too_large(e.to_string()))?;
        for row in 0..height {
            if row.is_multiple_of(16) && cancel.load(Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            for col in 0..width {
                let mut total = 0.0_f64;
                let mut count = 0_u32;
                for offset_row in 0..STEP {
                    for offset_col in 0..STEP {
                        if let Some(value) =
                            self.measured(col * STEP + offset_col, row * STEP + offset_row)
                        {
                            total += value as f64;
                            count += 1;
                        }
                    }
                }
                data.push(if count == 0 {
                    NODATA
                } else {
                    (total / count as f64) as f32
                });
            }
        }
        Ok(Self {
            // The corner is unchanged: a block starts where the cells it
            // covers start, and `min_x`/`max_y` address the corner rather than
            // the first cell center.
            min_x: self.min_x,
            max_y: self.max_y,
            width,
            height,
            resolution_m: self.resolution_m * STEP as f64,
            data,
        })
    }

    /// Cell accessors. Production code writes through `ingest` and reads the
    /// finished raster through the GeoTIFF; these exist so tests can build and
    /// inspect a raster directly.
    #[cfg(test)]
    #[inline]
    pub fn get(&self, col: usize, row: usize) -> f32 {
        if col < self.width && row < self.height {
            self.data[self.index(col, row)]
        } else {
            NODATA
        }
    }

    #[cfg(test)]
    #[inline]
    pub fn set(&mut self, col: usize, row: usize, val: f32) {
        if col < self.width && row < self.height {
            let idx = self.index(col, row);
            self.data[idx] = val;
        }
    }

    /// Ingests a single local-frame 3D point into the raster cell.
    ///
    /// DSM keeps the highest z per cell, DTM the lowest. Points west or north of the crop are
    /// rejected before the unsigned cast, which would otherwise saturate them into column/row 0.
    pub fn update_point(&mut self, x: f64, y: f64, z: f64, surface: Surface) {
        if x < self.min_x || y > self.max_y {
            return;
        }
        let col = ((x - self.min_x) / self.resolution_m) as usize;
        let row = ((self.max_y - y) / self.resolution_m) as usize;

        if col >= self.width || row >= self.height {
            return;
        }

        let idx = self.index(col, row);
        let current = self.data[idx];
        let z_f32 = z as f32;

        match surface {
            Surface::Dsm => {
                if current == NODATA || z_f32 > current {
                    self.data[idx] = z_f32;
                }
            }
            Surface::Dtm => {
                if current == NODATA || z_f32 < current {
                    self.data[idx] = z_f32;
                }
            }
        }
    }

    /// Cells holding a measurement or fill, i.e. not `NODATA`.
    pub fn filled_cells(&self) -> usize {
        self.data.iter().filter(|value| **value != NODATA).count()
    }

    /// Fills gaps with a focal average over a `radius_cells` window, repeated
    /// `passes` times so a wider void closes from its edges inward.
    ///
    /// Ground returns under dense canopy are sparse, so a DTM needs more
    /// aggressive filling than a DSM: a cell holding a DSM sample but no DTM
    /// sample yields no obstruction height at all.
    pub fn fill_gaps(&mut self, radius_cells: usize, passes: usize) -> SurfaceResult<()> {
        self.fill_gaps_with_support(radius_cells, passes, None)
    }

    fn fill_gaps_with_support(
        &mut self,
        radius_cells: usize,
        passes: usize,
        support: Option<(&mut geometry::SupportRaster, Surface)>,
    ) -> SurfaceResult<()> {
        self.fill_gaps_with_support_cancellable(
            radius_cells,
            passes,
            support,
            &AtomicBool::new(false),
        )
    }

    /// Focal fill that optionally carries per-cell support evidence alongside the values.
    /// Each pass reads a snapshot, so within a pass a filled cell never feeds its neighbours;
    /// that keeps rows independent for rayon. Stops early once no `NODATA` remains.
    /// Cancellation is polled per pass and per row, and a canceled run returns `Canceled`
    /// with the raster partially filled.
    pub(super) fn fill_gaps_with_support_cancellable(
        &mut self,
        radius_cells: usize,
        passes: usize,
        mut support: Option<(&mut geometry::SupportRaster, Surface)>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let _timing = compiler::span(compiler::BuildStage::Fill, 0, self.data.len() as u64);
        if radius_cells == 0 {
            return Ok(());
        }
        let rad = radius_cells as isize;
        let (width, height) = (self.width, self.height);
        let task_cancel = crate::engine::download_tracker::current_task_cancellation();
        for _ in 0..passes {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            if !self.data.contains(&NODATA) {
                return Ok(());
            }
            let scratch = try_clone_slice(&self.data)?;
            let evidence = support
                .as_ref()
                .map(|(raster, _)| try_clone_slice(&raster.cells))
                .transpose()?;
            let is_ground = support
                .as_ref()
                .is_some_and(|(_, kind)| *kind == Surface::Dtm);
            let resolution_m = self.resolution_m;
            // Every output row reads only `scratch`, so rows are independent.
            let fill_row =
                |row: usize,
                 output: &mut [f32],
                 mut output_evidence: Option<&mut [geometry::CellSupport]>| {
                    // The task flag's value 1 means "still running"; anything else is canceled.
                    if cancel.load(Ordering::Relaxed)
                        || task_cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1)
                    {
                        return;
                    }
                    for (col, cell) in output.iter_mut().enumerate() {
                        if *cell != NODATA {
                            continue;
                        }
                        let mut sum = 0.0f64;
                        let mut count = 0usize;
                        let mut sources = geometry::SupportAccumulator::default();
                        for dy in -rad..=rad {
                            let r = row as isize + dy;
                            if r < 0 || r >= height as isize {
                                continue;
                            }
                            for dx in -rad..=rad {
                                let c = col as isize + dx;
                                if c < 0 || c >= width as isize {
                                    continue;
                                }
                                let val = scratch[r as usize * width + c as usize];
                                if val != NODATA {
                                    sum += val as f64;
                                    count += 1;
                                    if let Some(evidence) = &evidence {
                                        sources.include(
                                            evidence[r as usize * width + c as usize],
                                            is_ground,
                                            (dx as f64).hypot(dy as f64) * resolution_m,
                                        );
                                    }
                                }
                            }
                        }
                        if count > 0 {
                            *cell = (sum / count as f64) as f32;
                            if let Some(evidence) = &mut output_evidence {
                                sources.apply(&mut evidence[col], is_ground, false);
                            }
                        }
                    }
                };
            if let Some((raster, _)) = &mut support {
                self.data
                    .par_chunks_mut(width)
                    .zip(raster.cells.par_chunks_mut(width))
                    .enumerate()
                    .for_each(|(row, (output, evidence))| fill_row(row, output, Some(evidence)));
            } else {
                self.data
                    .par_chunks_mut(width)
                    .enumerate()
                    .for_each(|(row, output)| fill_row(row, output, None));
            }
        }
        if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        Ok(())
    }

    /// Interpolates NoData runs bracketed by available values on a row and/or
    /// column. Unlike repeated focal filling, this crosses a large building in
    /// one pass and produces the ground plane needed beneath its roof.
    ///
    /// A directional estimate is skipped when its run reaches that axis's edge
    /// or exceeds `max_span_cells`. Where both directions are available their
    /// estimates are averaged, which reproduces a planar slope exactly and
    /// avoids favoring the raster orientation. Endpoints may already be focal
    /// estimates; tracked finishing retains their inherited support distances.
    #[cfg(test)]
    pub(super) fn interpolate_enclosed_gaps(&mut self, max_span_cells: usize) -> SurfaceResult<()> {
        self.interpolate_enclosed_gaps_with_support(max_span_cells, None)
    }

    #[cfg(test)]
    fn interpolate_enclosed_gaps_with_support(
        &mut self,
        max_span_cells: usize,
        support: Option<&mut geometry::SupportRaster>,
    ) -> SurfaceResult<()> {
        self.interpolate_enclosed_gaps_with_support_cancellable(
            max_span_cells,
            support,
            &AtomicBool::new(false),
        )
    }
    pub(super) fn interpolate_enclosed_gaps_with_support_cancellable(
        &mut self,
        max_span_cells: usize,
        mut support: Option<&mut geometry::SupportRaster>,
        cancel: &AtomicBool,
    ) -> SurfaceResult<()> {
        let _timing = compiler::span(compiler::BuildStage::Fill, 0, self.data.len() as u64);
        if max_span_cells == 0 || !self.data.contains(&NODATA) {
            return Ok(());
        }
        let mut sums = try_filled_vec(self.data.len(), 0.0f64)?;
        let mut counts = try_filled_vec(self.data.len(), 0u8)?;
        let mut evidence = support
            .as_ref()
            .map(|_| try_filled_vec(self.data.len(), geometry::SupportAccumulator::default()))
            .transpose()?;

        for row in 0..self.height {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            let row_start = row * self.width;
            let mut column = 0;
            while column < self.width {
                if self.data[row_start + column] != NODATA {
                    column += 1;
                    continue;
                }
                let gap_start = column;
                while column < self.width && self.data[row_start + column] == NODATA {
                    column += 1;
                }
                if gap_start == 0 || column == self.width {
                    continue;
                }
                let left = gap_start - 1;
                let right = column;
                let span = right - left;
                if span > max_span_cells + 1 {
                    continue;
                }
                let left_value = f64::from(self.data[row_start + left]);
                let right_value = f64::from(self.data[row_start + right]);
                for target in gap_start..right {
                    let fraction = (target - left) as f64 / span as f64;
                    let index = row_start + target;
                    sums[index] += left_value + (right_value - left_value) * fraction;
                    counts[index] += 1;
                    if let (Some(evidence), Some(support)) = (&mut evidence, &support) {
                        evidence[index].include(
                            support.cells[row_start + left],
                            true,
                            (target - left) as f64 * self.resolution_m,
                        );
                        evidence[index].include(
                            support.cells[row_start + right],
                            true,
                            (right - target) as f64 * self.resolution_m,
                        );
                    }
                }
            }
        }

        for column in 0..self.width {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
            {
                return Err(SurfaceError::canceled());
            }
            let mut row = 0;
            while row < self.height {
                if self.data[row * self.width + column] != NODATA {
                    row += 1;
                    continue;
                }
                let gap_start = row;
                while row < self.height && self.data[row * self.width + column] == NODATA {
                    row += 1;
                }
                if gap_start == 0 || row == self.height {
                    continue;
                }
                let above = gap_start - 1;
                let below = row;
                let span = below - above;
                if span > max_span_cells + 1 {
                    continue;
                }
                let above_value = f64::from(self.data[above * self.width + column]);
                let below_value = f64::from(self.data[below * self.width + column]);
                for target in gap_start..below {
                    let fraction = (target - above) as f64 / span as f64;
                    let index = target * self.width + column;
                    sums[index] += above_value + (below_value - above_value) * fraction;
                    counts[index] += 1;
                    if let (Some(evidence), Some(support)) = (&mut evidence, &support) {
                        evidence[index].include(
                            support.cells[above * self.width + column],
                            true,
                            (target - above) as f64 * self.resolution_m,
                        );
                        evidence[index].include(
                            support.cells[below * self.width + column],
                            true,
                            (below - target) as f64 * self.resolution_m,
                        );
                    }
                }
            }
        }

        for (index, count) in counts.into_iter().enumerate() {
            if index.is_multiple_of(4096)
                && (cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::current_task_active())
            {
                return Err(SurfaceError::canceled());
            }
            if count > 0 {
                self.data[index] = (sums[index] / f64::from(count)) as f32;
                if let (Some(evidence), Some(support)) = (&evidence, &mut support) {
                    evidence[index].apply(&mut support.cells[index], true, true);
                }
            }
        }
        Ok(())
    }
}

/// `vec![value; len]` that reports allocation failure as `SurfaceTooLarge` instead of aborting.
pub(in crate::engine::lidar) fn try_filled_vec<T: Copy>(
    len: usize,
    value: T,
) -> SurfaceResult<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(len).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not allocate LiDAR finishing scratch: {error}"),
        )
    })?;
    values.resize(len, value);
    Ok(values)
}

/// Fallible `slice.to_vec()`: `SurfaceTooLarge` on allocation failure rather than an abort.
pub(super) fn try_clone_slice<T: Copy>(slice: &[T]) -> SurfaceResult<Vec<T>> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(slice.len()).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            format!("could not allocate LiDAR finishing scratch: {error}"),
        )
    })?;
    copy.extend_from_slice(slice);
    Ok(copy)
}

/// `(width, height, cells)` for a crop at `resolution_m`, rounding up so the grid covers it.
/// Invalid bounds are `SurfaceIncomplete`; sizes that overflow `usize` are `SurfaceTooLarge`.
pub(super) fn raster_dimensions(
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
    resolution_m: f64,
) -> SurfaceResult<(usize, usize, usize)> {
    let values = [min_x, max_x, min_y, max_y, resolution_m];
    if values.iter().any(|value| !value.is_finite())
        || resolution_m <= 0.0
        || max_x <= min_x
        || max_y <= min_y
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "the LiDAR raster has invalid bounds or resolution",
        ));
    }
    let width_f = ((max_x - min_x) / resolution_m).ceil().max(1.0);
    let height_f = ((max_y - min_y) / resolution_m).ceil().max(1.0);
    if width_f > usize::MAX as f64 || height_f > usize::MAX as f64 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "the LiDAR raster dimensions exceed this platform's limits",
        ));
    }
    let width = width_f as usize;
    let height = height_f as usize;
    let cells = width.checked_mul(height).ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "the LiDAR raster cell count overflowed",
        )
    })?;
    Ok((width, height, cells))
}
