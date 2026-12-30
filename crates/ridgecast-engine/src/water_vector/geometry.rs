use std::sync::atomic::{AtomicUsize, Ordering};

/// Decoded water for one source tile. Coordinates are fractions of the tile (0..1, y down).
#[derive(Default)]
pub(super) struct VectorTile {
    pub polygons: Vec<Polygon>,
    /// Estimated heap footprint, charged against the service's memory budget.
    pub bytes: usize,
    /// SHA-256 of the encoded tile; identifies the content for render and cache keys.
    pub digest: [u8; 32],
}

/// One water body: `rings[0]` is the exterior, the rest are holes. Rings are closed.
pub(super) struct Polygon {
    pub rings: Vec<Vec<[f64; 2]>>,
    /// Exterior extent as `[min_x, min_y, max_x, max_y]`.
    bounds: [f64; 4],
    // Quantized rings may touch at shared endpoints. Keep their display
    // detail, but conservatively retain Site Finder candidates in this body.
    pub(super) placement_certifiable: bool,
}

impl Polygon {
    pub fn new(ring: Vec<[f64; 2]>) -> Self {
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for point in &ring {
            bounds[0] = bounds[0].min(point[0]);
            bounds[1] = bounds[1].min(point[1]);
            bounds[2] = bounds[2].max(point[0]);
            bounds[3] = bounds[3].max(point[1]);
        }
        Self {
            rings: vec![ring],
            bounds,
            placement_certifiable: true,
        }
    }

    /// Even-odd point-in-polygon over all rings (holes excluded). `None` if cancelled.
    pub fn contains_cancellable(
        &self,
        point: [f64; 2],
        canceled: &impl Fn() -> bool,
    ) -> Option<bool> {
        let mut inside = false;
        for (index, edge) in self
            .rings
            .iter()
            .flat_map(|ring| ring.windows(2))
            .enumerate()
        {
            if index % 4096 == 0 && canceled() {
                return None;
            }
            let [a, b] = [edge[0], edge[1]];
            if (a[1] > point[1]) != (b[1] > point[1])
                && point[0] < a[0] + (point[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1])
            {
                inside = !inside;
            }
        }
        Some(inside)
    }

    /// Certify a rectangle only when one water body contains the entire area.
    /// Reject a shoreline or island touching its interior. This intentionally
    /// misses some areas covered by a union; it never uses sampling as proof.
    pub fn covers_rectangle(&self, rect: [f64; 4], canceled: &impl Fn() -> bool) -> bool {
        if !self.placement_certifiable
            || rect[0] < self.bounds[0]
            || rect[1] < self.bounds[1]
            || rect[2] > self.bounds[2]
            || rect[3] > self.bounds[3]
        {
            return false;
        }
        let centre = [(rect[0] + rect[2]) * 0.5, (rect[1] + rect[3]) * 0.5];
        if !self.contains_cancellable(centre, canceled).unwrap_or(false) {
            return false;
        }
        // Clip each edge against the open rectangle. Any edge inside implies
        // mixed or uncertain coverage, including islands smaller than a pixel.
        for (index, edge) in self
            .rings
            .iter()
            .flat_map(|ring| ring.windows(2))
            .enumerate()
        {
            if index % 4096 == 0 && canceled() {
                return false;
            }
            let [a, b] = [edge[0], edge[1]];
            let mut low = 0.0f64;
            let mut high = 1.0f64;
            let mut intersects = true;
            for axis in 0..2 {
                let delta = b[axis] - a[axis];
                if delta == 0.0 {
                    if a[axis] <= rect[axis] || a[axis] >= rect[axis + 2] {
                        intersects = false;
                        break;
                    }
                } else {
                    let first = (rect[axis] - a[axis]) / delta;
                    let second = (rect[axis + 2] - a[axis]) / delta;
                    low = low.max(first.min(second));
                    high = high.min(first.max(second));
                }
            }
            if intersects && low < high && high > 0.0 && low < 1.0 {
                return false;
            }
        }
        true
    }
}

impl VectorTile {
    /// Four subrows with exact horizontal span coverage, in source tile space.
    ///
    /// `rect` is the `[left, top, right, bottom]` part of the tile to draw, stretched over
    /// `width` x `height` pixels. Returns row-major coverage in `[0, 1]` (1 is water), or `None`
    /// for an empty or oversized (over 16M pixels) request or when `cancel` no longer equals
    /// `expected`.
    pub fn rasterize(
        &self,
        rect: [f64; 4],
        width: usize,
        height: usize,
        cancel: &AtomicUsize,
        expected: usize,
    ) -> Option<Vec<f32>> {
        let pixels = width.checked_mul(height)?;
        if pixels > 16_777_216
            || width == 0
            || height == 0
            || rect[2] <= rect[0]
            || rect[3] <= rect[1]
        {
            return None;
        }
        if cancel.load(Ordering::Relaxed) != expected {
            return None;
        }
        let mut result = vec![0.0f32; pixels];
        let mut visible = Vec::new();
        for polygon in &self.polygons {
            if cancel.load(Ordering::Relaxed) != expected {
                return None;
            }
            if polygon.bounds[2] < rect[0]
                || polygon.bounds[0] > rect[2]
                || polygon.bounds[3] < rect[1]
                || polygon.bounds[1] > rect[3]
            {
                continue;
            }
            let edges: Vec<_> = polygon
                .rings
                .iter()
                .flat_map(|ring| ring.windows(2))
                .filter(|edge| {
                    edge[0][1] != edge[1][1]
                        && edge[0][1].max(edge[1][1]) >= rect[1]
                        && edge[0][1].min(edge[1][1]) <= rect[3]
                })
                .collect();
            visible.push(edges);
        }
        let mut crossings = Vec::new();
        let mut spans = Vec::<[f64; 2]>::new();
        for y in 0..height {
            if cancel.load(Ordering::Relaxed) != expected {
                return None;
            }
            for subrow in 0..4 {
                let row = rect[1]
                    + (y as f64 + (subrow as f64 + 0.5) / 4.0) / height as f64
                        * (rect[3] - rect[1]);
                spans.clear();
                for edges in &visible {
                    crossings.clear();
                    for (i, edge) in edges.iter().enumerate() {
                        if i % 4096 == 0 && cancel.load(Ordering::Relaxed) != expected {
                            return None;
                        }
                        let [a, b] = [edge[0], edge[1]];
                        if (a[1] > row) != (b[1] > row) {
                            crossings.push(a[0] + (row - a[1]) * (b[0] - a[0]) / (b[1] - a[1]));
                        }
                    }
                    crossings.sort_unstable_by(f64::total_cmp);
                    for span in crossings.as_chunks::<2>().0 {
                        let start = ((span[0] - rect[0]) / (rect[2] - rect[0]) * width as f64)
                            .clamp(0.0, width as f64);
                        let end = ((span[1] - rect[0]) / (rect[2] - rect[0]) * width as f64)
                            .clamp(0.0, width as f64);
                        if start < end {
                            spans.push([start, end]);
                        }
                    }
                }
                spans.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]));
                let mut covered_until = 0.0f64;
                for &[start, end] in &spans {
                    let start = start.max(covered_until);
                    if start >= end {
                        continue;
                    }
                    covered_until = end;
                    for x in start.floor() as usize..end.ceil() as usize {
                        result[y * width + x] +=
                            ((end.min(x as f64 + 1.0) - start.max(x as f64)) / 4.0) as f32;
                    }
                }
            }
        }
        Some(result)
    }
}

#[cfg(test)]
#[path = "geometry_tests.rs"]
mod tests;
