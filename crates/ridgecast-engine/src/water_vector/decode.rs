//! Bounded, decode-only reader for the Mapbox Vector Tile 2.x wire format.

use super::geometry::{Polygon, VectorTile};
use sha2::{Digest, Sha256};

/// Per-tile vertex budget; bounds memory and decode time for downloaded (untrusted) tiles.
const MAX_VERTICES: usize = 1_000_000;
/// Cap on raw geometry command/parameter words per feature (a vertex needs up to three).
const MAX_GEOMETRY_WORDS: usize = MAX_VERTICES * 3 + 16;
// A sweep can still have quadratic candidate overlap. Conservatively fall
// back for pathological topology rather than monopolizing an acquisition
// worker, even when the input is geometrically valid and under the byte limit.
const MAX_TOPOLOGY_COMPARISONS: usize = 8_000_000;

struct Proto<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Proto<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    /// Reads a base-128 varint, rejecting truncation and values that overflow `u64`.
    fn integer(&mut self) -> Result<u64, String> {
        let mut result = 0u64;
        for shift in (0..70).step_by(7) {
            let byte = *self.bytes.get(self.offset).ok_or("Truncated MVT integer")?;
            self.offset += 1;
            if shift == 63 && byte > 1 {
                return Err("Overflowing MVT integer".into());
            }
            result |= u64::from(byte & 127) << shift;
            if byte & 128 == 0 {
                return Ok(result);
            }
        }
        Err("Overflowing MVT integer".into())
    }

    fn slice(&mut self) -> Result<&'a [u8], String> {
        let length = usize::try_from(self.integer()?).map_err(|_| "MVT length overflow")?;
        let end = self
            .offset
            .checked_add(length)
            .ok_or("MVT length overflow")?;
        let bytes = self
            .bytes
            .get(self.offset..end)
            .ok_or("Truncated MVT field")?;
        self.offset = end;
        Ok(bytes)
    }

    /// Reads the next field key as `(field number, wire type)`; `Ok(None)` at a clean end of input.
    fn field(&mut self) -> Result<Option<(u32, u8)>, String> {
        if self.offset == self.bytes.len() {
            return Ok(None);
        }
        let key = self.integer()?;
        let field = u32::try_from(key >> 3).map_err(|_| "MVT field overflow")?;
        if field == 0 || field > 0x1fff_ffff {
            return Err("Invalid MVT field".into());
        }
        Ok(Some((field, (key & 7) as u8)))
    }

    fn skip(&mut self, wire: u8) -> Result<(), String> {
        let length = match wire {
            0 => {
                self.integer()?;
                return Ok(());
            }
            1 => 8,
            2 => {
                self.slice()?;
                return Ok(());
            }
            5 => 4,
            _ => return Err("Unsupported MVT wire type".into()),
        };
        self.offset = self
            .offset
            .checked_add(length)
            .ok_or("MVT length overflow")?;
        if self.offset > self.bytes.len() {
            return Err("Truncated MVT field".into());
        }
        Ok(())
    }
}

/// Decodes the `water` layer's polygons from an uncompressed MVT into tile-fraction coordinates
/// (0..1 across the extent; buffer coordinates outside that range are kept). Other layers are
/// only checked for well-formedness. Every malformed, oversized, or topologically invalid input
/// is an `Err` (never a panic), and `Err("Canceled")` means `canceled` fired. A tile with no
/// water polygons decodes successfully to an empty tile, which callers treat as authoritative land.
/// The result also carries a SHA-256 of `bytes` and an estimated heap footprint in `bytes`.
pub(super) fn decode(bytes: &[u8], canceled: &impl Fn() -> bool) -> Result<VectorTile, String> {
    if bytes.is_empty() {
        return Err("Empty vector response".into());
    }
    let mut tile = VectorTile::default();
    let mut input = Proto::new(bytes);
    let mut vertices = 0;
    let mut comparisons = 0;
    let mut layers = std::collections::HashSet::new();
    while let Some((field, wire)) = input.field()? {
        if canceled() {
            return Err("Canceled".into());
        }
        if field == 3 && wire == 2 {
            let layer_bytes = input.slice()?;
            let mut layer = Proto::new(layer_bytes);
            let mut name = None;
            let mut extent = None;
            let mut version = None;
            while let Some((field, wire)) = layer.field()? {
                match (field, wire) {
                    (1, 2) => {
                        if name.is_some() {
                            return Err("Duplicate layer name field".into());
                        }
                        name = Some(
                            std::str::from_utf8(layer.slice()?)
                                .map_err(|_| "Invalid layer name")?,
                        );
                    }
                    (5, 0) => {
                        extent = Some(
                            u32::try_from(layer.integer()?).map_err(|_| "MVT extent overflow")?,
                        )
                    }
                    (15, 0) => version = Some(layer.integer()?),
                    _ => layer.skip(wire)?,
                }
            }
            let name = name.ok_or("Missing MVT layer name")?;
            if !layers.insert(name) {
                return Err("Duplicate MVT layer".into());
            }
            let extent = extent.ok_or("Missing MVT layer extent")?;
            if version.is_none() || extent == 0 || extent > 1_000_000 {
                return Err("Missing layer version or invalid extent".into());
            }
            if name != "water" {
                continue;
            }
            if version != Some(2) {
                return Err("Unsupported water layer version or extent".into());
            }
            let mut layer = Proto::new(layer_bytes);
            while let Some((field, wire)) = layer.field()? {
                if canceled() {
                    return Err("Canceled".into());
                }
                if field == 2 && wire == 2 {
                    let mut feature = Proto::new(layer.slice()?);
                    let mut kind = None;
                    let mut geometry = Vec::new();
                    while let Some((field, wire)) = feature.field()? {
                        match (field, wire) {
                            (3, 0) => kind = Some(feature.integer()?),
                            (4, 2) => {
                                let mut packed = Proto::new(feature.slice()?);
                                while packed.offset < packed.bytes.len() {
                                    if geometry.len() >= MAX_GEOMETRY_WORDS {
                                        return Err("MVT geometry limit".into());
                                    }
                                    if geometry.len() % 4096 == 0 && canceled() {
                                        return Err("Canceled".into());
                                    }
                                    geometry.push(
                                        u32::try_from(packed.integer()?)
                                            .map_err(|_| "Geometry integer overflow")?,
                                    );
                                }
                            }
                            (4, 0) => {
                                if geometry.len() >= MAX_GEOMETRY_WORDS {
                                    return Err("MVT geometry limit".into());
                                }
                                geometry.push(
                                    u32::try_from(feature.integer()?)
                                        .map_err(|_| "Geometry integer overflow")?,
                                );
                            }
                            _ => feature.skip(wire)?,
                        }
                    }
                    if kind == Some(3) {
                        polygons(
                            &geometry,
                            extent,
                            &mut vertices,
                            &mut tile.polygons,
                            &mut comparisons,
                            canceled,
                        )?;
                    } else if !matches!(kind, Some(0..=2)) {
                        return Err("Missing or invalid feature type".into());
                    }
                } else {
                    layer.skip(wire)?;
                }
            }
        } else {
            input.skip(wire)?;
        }
    }
    if layers.is_empty() {
        return Err("Missing vector layers".into());
    }
    tile.bytes = vertices * std::mem::size_of::<[f64; 2]>()
        + tile.polygons.capacity() * std::mem::size_of::<Polygon>()
        + tile
            .polygons
            .iter()
            .map(|p| {
                p.rings.capacity() * std::mem::size_of::<Vec<[f64; 2]>>()
                    + p.rings
                        .iter()
                        .map(|r| (r.capacity() - r.len()) * std::mem::size_of::<[f64; 2]>())
                        .sum::<usize>()
            })
            .sum::<usize>();
    let mut digest = Sha256::new();
    for chunk in bytes.chunks(64 * 1024) {
        if canceled() {
            return Err("Canceled".into());
        }
        digest.update(chunk);
    }
    tile.digest = digest.finalize().into();
    Ok(tile)
}

/// Parses one feature's polygon commands into `output`. A positive signed area starts a new
/// exterior ring (MVT exteriors are clockwise in y-down tile space); a negative one is a hole of
/// the most recent exterior. Each finished polygon is topology-validated. `vertices` and
/// `comparisons` accumulate across the whole tile so the limits apply per tile, not per feature.
fn polygons(
    words: &[u32],
    extent: u32,
    vertices: &mut usize,
    output: &mut Vec<Polygon>,
    comparisons: &mut usize,
    canceled: &impl Fn() -> bool,
) -> Result<(), String> {
    let mut index = 0usize;
    let mut cursor = [0i32; 2];
    let mut polygon: Option<Polygon> = None;
    while index < words.len() {
        if canceled() {
            return Err("Canceled".into());
        }
        if words[index] != 9 {
            return Err("Polygon must start with MoveTo(1)".into());
        }
        index += 1;
        let mut ring = Vec::new();
        point(words, &mut index, &mut cursor, extent, &mut ring)?;
        let command = *words.get(index).ok_or("Missing polygon LineTo")?;
        index += 1;
        let count = (command >> 3) as usize;
        if command & 7 != 2 || !(2..=MAX_VERTICES).contains(&count) {
            return Err("Invalid polygon LineTo".into());
        }
        *vertices = vertices
            .checked_add(count + 2)
            .ok_or("Vertex count overflow")?;
        if *vertices > MAX_VERTICES || words.len().saturating_sub(index) < count * 2 + 1 {
            return Err("MVT vertex limit or truncated geometry".into());
        }
        for n in 0..count {
            if n % 4096 == 0 && canceled() {
                return Err("Canceled".into());
            }
            let previous = cursor;
            point(words, &mut index, &mut cursor, extent, &mut ring)?;
            if previous == cursor {
                return Err("Zero-length polygon edge".into());
            }
        }
        if words.get(index) != Some(&15) || ring.first() == ring.last() {
            return Err("Invalid polygon ClosePath".into());
        }
        index += 1;
        ring.push(ring[0]);
        let area: f64 = ring
            .windows(2)
            .map(|edge| edge[0][0] * edge[1][1] - edge[1][0] * edge[0][1])
            .sum();
        if area == 0.0 || !area.is_finite() {
            return Err("Degenerate polygon ring".into());
        }
        if area > 0.0 {
            if let Some(mut polygon) = polygon.take() {
                polygon.placement_certifiable = validate_polygon(&polygon, comparisons, canceled)?;
                output.push(polygon);
            }
            polygon = Some(Polygon::new(ring));
        } else {
            let exterior = polygon.as_mut().ok_or("Hole precedes exterior ring")?;
            exterior.rings.push(ring);
        }
    }
    let mut polygon = polygon.ok_or("Missing polygon geometry")?;
    polygon.placement_certifiable = validate_polygon(&polygon, comparisons, canceled)?;
    output.push(polygon);
    Ok(())
}

/// Counts one topology comparison, failing past `MAX_TOPOLOGY_COMPARISONS` and polling
/// cancellation every 4096 comparisons.
fn topology_checkpoint(
    comparisons: &mut usize,
    canceled: &impl Fn() -> bool,
) -> Result<(), String> {
    if *comparisons >= MAX_TOPOLOGY_COMPARISONS {
        return Err("MVT topology limit".into());
    }
    if (*comparisons).is_multiple_of(4096) && canceled() {
        return Err("Canceled".into());
    }
    *comparisons += 1;
    Ok(())
}

fn cross(a: [f64; 2], b: [f64; 2], point: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
}

enum Intersection {
    None,
    PointTouch,
    CrossingOrOverlap,
}

fn segment_intersection(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> Intersection {
    let sides = [
        cross(a, b, c),
        cross(a, b, d),
        cross(c, d, a),
        cross(c, d, b),
    ];
    let opposite =
        |first: f64, second: f64| (first > 0.0 && second < 0.0) || (first < 0.0 && second > 0.0);
    let on_segment = |point: [f64; 2], start: [f64; 2], end: [f64; 2]| {
        (0..2).all(|axis| {
            point[axis] >= start[axis].min(end[axis]) && point[axis] <= start[axis].max(end[axis])
        })
    };
    if opposite(sides[0], sides[1]) && opposite(sides[2], sides[3]) {
        return Intersection::CrossingOrOverlap;
    }
    let mut touch = None;
    for (side, point, start, end) in [
        (sides[0], c, a, b),
        (sides[1], d, a, b),
        (sides[2], a, c, d),
        (sides[3], b, c, d),
    ] {
        if side == 0.0 && on_segment(point, start, end) {
            if touch.is_some_and(|earlier| earlier != point) {
                return Intersection::CrossingOrOverlap;
            }
            touch = Some(point);
        }
    }
    if touch.is_some() {
        Intersection::PointTouch
    } else {
        Intersection::None
    }
}

fn corner_neighbors(ring: &[[f64; 2]], edge_start: usize, corner: [f64; 2]) -> [[f64; 2]; 2] {
    let index = edge_start + usize::from(ring[edge_start] != corner);
    let count = ring.len() - 1;
    [ring[(index + count - 1) % count], ring[(index + 1) % count]]
}

/// At a shared vertex, the rings cross if their outgoing edges alternate around it.
fn crosses_at_corner(corner: [f64; 2], first: [[f64; 2]; 2], second: [[f64; 2]; 2]) -> bool {
    let [start, end] = first;
    let wide_sector = cross(corner, start, end) <= 0.0;
    let in_sector = |point| {
        let past_start = cross(corner, start, point) > 0.0;
        let before_end = cross(corner, point, end) > 0.0;
        if wide_sector {
            past_start || before_end
        } else {
            past_start && before_end
        }
    };
    in_sector(second[0]) != in_sector(second[1])
}

fn ring_contains(
    ring: &[[f64; 2]],
    point: [f64; 2],
    comparisons: &mut usize,
    canceled: &impl Fn() -> bool,
) -> Result<bool, String> {
    let mut inside = false;
    for edge in ring.windows(2) {
        topology_checkpoint(comparisons, canceled)?;
        let [a, b] = [edge[0], edge[1]];
        if (a[1] > point[1]) != (b[1] > point[1])
            && point[0] < a[0] + (point[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1])
        {
            inside = !inside;
        }
    }
    Ok(inside)
}

/// Rejects self-intersecting rings, crossing or nested holes, and holes outside the exterior,
/// using a left-to-right sweep over edges. Returns whether the polygon is certifiable for
/// Site Finder placement. Polygons with tangencies between rings at shared endpoints remain
/// drawable and cannot exclude sites.
fn validate_polygon(
    polygon: &Polygon,
    comparisons: &mut usize,
    canceled: &impl Fn() -> bool,
) -> Result<bool, String> {
    // Keep only indices into the bounded geometry. Buffer coordinates are
    // valid; this checks topology without clipping rings to the tile extent.
    let mut edges = Vec::new();
    for (ring_index, ring) in polygon.rings.iter().enumerate() {
        for vertex in 0..ring.len() - 1 {
            if edges.len() % 4096 == 0 && canceled() {
                return Err("Canceled".into());
            }
            edges.push((ring_index, vertex));
        }
    }
    let edge = |(ring, vertex): (usize, usize)| {
        [polygon.rings[ring][vertex], polygon.rings[ring][vertex + 1]]
    };
    edges.sort_unstable_by(|&first, &second| {
        let [a, b] = edge(first);
        let [c, d] = edge(second);
        a[0].min(b[0]).total_cmp(&c[0].min(d[0]))
    });
    let mut active = Vec::<(usize, usize)>::new();
    let mut placement_certifiable = true;
    let mut exterior_touches_hole = false;
    for (ring, vertex) in edges {
        if canceled() {
            return Err("Canceled".into());
        }
        let [a, b] = edge((ring, vertex));
        let left = a[0].min(b[0]);
        let mut index = 0;
        while index < active.len() {
            topology_checkpoint(comparisons, canceled)?;
            let (other_ring, other_vertex) = active[index];
            let [c, d] = edge((other_ring, other_vertex));
            if c[0].max(d[0]) < left {
                active.swap_remove(index);
                continue;
            }
            index += 1;
            if a[1].max(b[1]) < c[1].min(d[1]) || c[1].max(d[1]) < a[1].min(b[1]) {
                continue;
            }
            let count = polygon.rings[ring].len() - 1;
            if ring == other_ring
                && ((vertex + 1) % count == other_vertex || (other_vertex + 1) % count == vertex)
            {
                let (common, first, second) = if b == c { (b, a, d) } else { (a, b, c) };
                let dot = (first[0] - common[0]) * (second[0] - common[0])
                    + (first[1] - common[1]) * (second[1] - common[1]);
                if cross(common, first, second) == 0.0 && dot > 0.0 {
                    return Err("Overlapping adjacent polygon edges".into());
                }
                continue;
            }
            match segment_intersection(a, b, c, d) {
                Intersection::None => {}
                Intersection::PointTouch if ring != other_ring => {
                    let corner = if a == c || a == d {
                        a
                    } else if b == c || b == d {
                        b
                    } else {
                        return Err("Intersecting polygon rings or edges".into());
                    };
                    let first = corner_neighbors(&polygon.rings[ring], vertex, corner);
                    let second = corner_neighbors(&polygon.rings[other_ring], other_vertex, corner);
                    if crosses_at_corner(corner, first, second) {
                        return Err("Intersecting polygon rings or edges".into());
                    }
                    exterior_touches_hole |= ring == 0 || other_ring == 0;
                    placement_certifiable = false;
                }
                _ => return Err("Intersecting polygon rings or edges".into()),
            }
        }
        active.push((ring, vertex));
    }
    for (index, hole) in polygon.rings.iter().enumerate().skip(1) {
        // A boundary vertex cannot establish containment at an exterior contact.
        // Check the open edges, where the sweep has ruled out intersections.
        if exterior_touches_hole {
            for edge in hole.windows(2) {
                let midpoint = [
                    (edge[0][0] + edge[1][0]) * 0.5,
                    (edge[0][1] + edge[1][1]) * 0.5,
                ];
                if !ring_contains(&polygon.rings[0], midpoint, comparisons, canceled)? {
                    return Err("Hole outside exterior ring".into());
                }
            }
        } else if !ring_contains(&polygon.rings[0], hole[0], comparisons, canceled)? {
            return Err("Hole outside exterior ring".into());
        }
        let probe = |ring: &[[f64; 2]]| {
            if placement_certifiable {
                ring[0]
            } else {
                [
                    (ring[0][0] + ring[1][0]) * 0.5,
                    (ring[0][1] + ring[1][1]) * 0.5,
                ]
            }
        };
        for earlier in &polygon.rings[1..index] {
            if ring_contains(earlier, probe(hole), comparisons, canceled)?
                || ring_contains(hole, probe(earlier), comparisons, canceled)?
            {
                return Err("Nested polygon holes".into());
            }
        }
    }
    Ok(placement_certifiable)
}

/// Reads one zigzag-encoded (dx, dy) pair, advances the integer `cursor`, and appends the new
/// position to `ring` as a fraction of `extent`.
fn point(
    words: &[u32],
    index: &mut usize,
    cursor: &mut [i32; 2],
    extent: u32,
    ring: &mut Vec<[f64; 2]>,
) -> Result<(), String> {
    for coordinate in cursor.iter_mut() {
        let word = *words.get(*index).ok_or("Truncated polygon coordinate")?;
        *index += 1;
        let delta = ((word >> 1) as i32) ^ -((word & 1) as i32);
        if delta == i32::MIN {
            return Err("Unsupported polygon parameter".into());
        }
        *coordinate = coordinate
            .checked_add(delta)
            .ok_or("Polygon coordinate overflow")?;
    }
    ring.push([
        f64::from(cursor[0]) / f64::from(extent),
        f64::from(cursor[1]) / f64::from(extent),
    ]);
    Ok(())
}

#[cfg(test)]
#[path = "decode_tests.rs"]
mod tests;
