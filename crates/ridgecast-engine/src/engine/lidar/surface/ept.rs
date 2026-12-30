use super::points::WGS84_A;
use super::{
    DecodeArea, LocalFrame, SourceCrs, SurfaceBuild, SurfaceError, SurfaceErrorCode, SurfacePair,
    SurfaceResult, compiler, decode_point_chunks_scaled, geometry, lidar_download_type, memory,
    native, runtime, surface_pairs_for_crops,
};
use rayon::prelude::*;
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Nodes fetched per parallel batch. Bounds peak memory: only one batch of
/// decoded points is resident at a time.
const FETCH_BATCH: usize = 32;

/// Refuses to walk an unbounded slice of a national dataset. A corridor or node
/// blob cropped to the ground it needs runs to a few thousand nodes even at
/// link lengths of tens of kilometers.
///
/// Each request/acquisition owns this budget, including its additive ancestors.
/// Exceeding it relaxes the depth up to [`MAX_DEPTH_RELAXATION`] levels; a
/// transport union of independent selections never imposes another budget.
pub(super) const MAX_NODES: usize = 4_096;

/// The hierarchy was intentionally made coarser to keep an EPT request within
/// `MAX_NODES`.  This is recorded by the planning pass as well as reported
/// by an on-demand build, so it is visible before point-cloud downloads start.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NodeBudgetFallback {
    /// The depth needed to match the requested DSM cell size.
    pub requested_depth: u32,
    /// The deepest level that fit within the node budget.
    pub selected_depth: u32,
    /// The request had at least this many nodes before the walk stopped.
    pub requested_nodes_at_least: usize,
    /// Nodes in the selected, coarser hierarchy walk.
    pub selected_nodes: usize,
    /// Approximate EPT source spacing at the requested depth, in local meters.
    pub requested_spacing_m: f64,
    /// Approximate EPT source spacing at the selected depth, in local meters.
    pub selected_spacing_m: f64,
}

/// Tiles selected for a planned download, plus any quality reduction needed
/// to make the hierarchy walk bounded.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedTiles {
    pub tiles: Vec<PlannedTile>,
    pub budget_fallback: Option<NodeBudgetFallback>,
    pub detail: SourceDetail,
    pub(crate) base_url: String,
    /// Frozen transport choices; canonical dataset/dependency identities stay unchanged.
    pub(super) asset_mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
    pub(super) frame: LocalFrame,
    pub(super) rings: Vec<Vec<(f64, f64)>>,
    pub(super) crops: Vec<(f64, f64, f64, f64)>,
    pub(super) crs: SourceCrs,
    pub(super) vertical_scale_m: f64,
    pub(super) integrity: [u8; 32],
}

impl PlannedTiles {
    /// Owned heap bytes (allocator capacities) for memory-budget accounting.
    pub(crate) fn retained_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
            + self.tiles.capacity() * std::mem::size_of::<PlannedTile>()
            + self
                .tiles
                .iter()
                .map(|tile| tile.key.capacity())
                .sum::<usize>()
            + self.base_url.capacity()
            + self.asset_mirrors.as_ref().map_or(0, |mirrors| {
                mirrors.capacity()
                    * std::mem::size_of::<crate::engine::geodata_sources::MirrorEndpoint>()
                    + mirrors
                        .iter()
                        .map(|m| m.label.capacity() + m.url_template.capacity())
                        .sum::<usize>()
            })
            + self.detail.dataset.capacity()
            + self.rings.capacity() * std::mem::size_of::<Vec<(f64, f64)>>()
            + self
                .rings
                .iter()
                .map(|ring| ring.capacity() * std::mem::size_of::<(f64, f64)>())
                .sum::<usize>()
            + self.crops.capacity() * std::mem::size_of::<(f64, f64, f64, f64)>()) as u64
    }
    /// Re-checks a frozen selection before it is used: sane sizes, parseable node keys, finite
    /// bounds, and a digest of tiles/detail/fallback matching the one taken at planning time.
    fn validate_integrity(&self) -> SurfaceResult<()> {
        if self.tiles.len() > MAX_NODES
            || !self.vertical_scale_m.is_finite()
            || self.vertical_scale_m <= 0.0
            || !self.detail.valid()
            || self.tiles.iter().any(|tile| {
                tile.key.len() > 64
                    || EptNode::parse(&tile.key).is_none()
                    || ![tile.bounds.0, tile.bounds.1, tile.bounds.2, tile.bounds.3]
                        .iter()
                        .all(|v| v.is_finite())
            })
        {
            return Err(geometry::invalid_geometry("invalid frozen EPT selection"));
        }
        let actual = crate::engine::coverage_cache::stable_digest(&(
            &self.tiles,
            &self.detail,
            &self.budget_fallback,
            &self.asset_mirrors,
            self.vertical_scale_m,
        ));
        if actual != self.integrity {
            return Err(geometry::invalid_geometry(
                "the frozen EPT selection was modified",
            ));
        }
        Ok(())
    }
}

/// Output grid spacing and nominal EPT input detail are distinct quantities.
/// The digest binds validated metadata, exact geometry and additive dependencies.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SourceDetail {
    /// 64-hex-digit digest identifying the dataset (checked by `valid`).
    pub dataset: String,
    pub requested_grid_spacing_m: f64,
    pub requested_depth: u32,
    pub selected_depth: u32,
    pub requested_source_spacing_m: f64,
    pub selected_source_spacing_m: f64,
    pub selected_nodes: usize,
    /// Finest populated additive node actually present, distinct from the depth cap.
    pub deepest_populated_depth: Option<u32>,
    pub finest_populated_spacing_m: Option<f64>,
    pub maximum_depth_limited: bool,
    pub budget_fallback: Option<NodeBudgetFallback>,
    pub dependency_digest: [u8; 32],
}
impl SourceDetail {
    /// Consistency check for detail read back from a manifest or cache. Spacing doubles per
    /// octree level, so spacing ratios must equal 2^(depth difference).
    pub(crate) fn valid(&self) -> bool {
        self.requested_depth <= 21
            && self.selected_depth <= self.requested_depth
            && self.requested_depth - self.selected_depth <= MAX_DEPTH_RELAXATION
            && self.selected_nodes <= MAX_NODES
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && match (
                self.deepest_populated_depth,
                self.finest_populated_spacing_m,
            ) {
                (None, None) => self.selected_nodes == 0,
                (Some(depth), Some(spacing)) => {
                    self.selected_nodes > 0
                        && depth <= self.selected_depth
                        && spacing.is_finite()
                        && spacing > 0.0
                        && (spacing / self.selected_source_spacing_m
                            - 2_f64.powi((self.selected_depth - depth) as i32))
                        .abs()
                            < 1e-6
                }
                _ => false,
            }
            && [
                self.requested_grid_spacing_m,
                self.requested_source_spacing_m,
                self.selected_source_spacing_m,
            ]
            .iter()
            .all(|v| v.is_finite() && *v > 0.0)
            && (self.selected_source_spacing_m / self.requested_source_spacing_m
                - 2_f64.powi((self.requested_depth - self.selected_depth) as i32))
            .abs()
                < 1e-6
            && self.budget_fallback.is_some() == (self.selected_depth < self.requested_depth)
            && self.budget_fallback.as_ref().is_none_or(|b| {
                b.requested_depth == self.requested_depth
                    && b.selected_depth == self.selected_depth
                    && b.selected_nodes == self.selected_nodes
                    && b.requested_nodes_at_least > MAX_NODES
                    && b.requested_spacing_m == self.requested_source_spacing_m
                    && b.selected_spacing_m == self.selected_source_spacing_m
            })
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EptHeader {
    /// `[min_x, min_y, min_z, max_x, max_y, max_z]` of the octree *cube*, in
    /// the dataset's own CRS.
    pub bounds: [f64; 6],
    /// Deserialized for completeness; the walk is driven by the hierarchy.
    pub points: u64,
    /// Voxels per cube edge within a single node — a point-density parameter,
    /// not a distance. Node extent comes from `bounds`, never from this.
    pub span: u32,
    #[serde(default)]
    pub srs: EptSrs,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
/// The `srs` block of `ept.json`; `horizontal` is the EPSG code as a string.
pub struct EptSrs {
    #[serde(default)]
    pub authority: Option<String>,
    #[serde(default)]
    pub horizontal: Option<String>,
    #[serde(default, skip_serializing)]
    pub wkt: Option<String>,
}

impl EptHeader {
    /// Validates the header (finite, ordered bounds; non-zero span; coordinates inside the
    /// CRS's domain) and resolves its CRS. Remote metadata is untrusted, so every failure is an
    /// error rather than a panic; an absent authority is taken to be EPSG.
    pub(super) fn crs(&self) -> SurfaceResult<SourceCrs> {
        if !self.bounds.iter().all(|v| v.is_finite())
            || self.span == 0
            || (0..3).any(|i| self.bounds[i] > self.bounds[i + 3])
            || self.bounds[0] >= self.bounds[3]
            || self.bounds[1] >= self.bounds[4]
            || !(0..2).all(|i| (self.bounds[i + 3] - self.bounds[i]).is_finite())
        {
            return Err(geometry::invalid_geometry(
                "invalid EPT bounds or zero span",
            ));
        }
        let authority = self.srs.authority.as_deref().unwrap_or("EPSG");
        let horizontal = self.srs.horizontal.as_deref().unwrap_or_default();
        if !authority.eq_ignore_ascii_case("EPSG") {
            return Err(SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("unsupported LiDAR CRS authority {authority}"),
            ));
        }
        let code: u32 = if horizontal.is_empty() {
            self.srs
                .wkt
                .as_deref()
                .map(super::super::remote::crs::wkt_epsg)
                .transpose()?
                .flatten()
                .ok_or_else(|| {
                    SurfaceError::new(
                        SurfaceErrorCode::PdalFailed,
                        "EPT has no horizontal EPSG declaration",
                    )
                })?
        } else {
            horizontal.parse().map_err(|_| {
                SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    format!("LiDAR acquisition declares an unreadable EPSG code {horizontal:?}"),
                )
            })?
        };
        let crs = SourceCrs::from_epsg(code).ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!(
                    "LiDAR acquisition uses EPSG:{code}, which this build cannot reproject; \
                     no supported EPSG projection definition is available"
                ),
            )
        })?;
        let valid_xy = match crs {
            SourceCrs::Wgs84 => {
                [-180.0..=180.0, -90.0..=90.0]
                    .iter()
                    .enumerate()
                    .all(|(i, range)| {
                        range.contains(&self.bounds[i]) && range.contains(&self.bounds[i + 3])
                    })
            }
            SourceCrs::WebMercator => [0, 1, 3, 4]
                .iter()
                .all(|&i| self.bounds[i].abs() <= 20_037_509.0),
            SourceCrs::Utm { .. } => {
                self.bounds[0] >= -1_000_000.0
                    && self.bounds[3] <= 2_000_000.0
                    && self.bounds[1] >= -1_000_000.0
                    && self.bounds[4] <= 11_000_000.0
            }
            SourceCrs::Epsg(_) => [
                (self.bounds[0], self.bounds[1]),
                (self.bounds[3], self.bounds[1]),
                (self.bounds[0], self.bounds[4]),
                (self.bounds[3], self.bounds[4]),
            ]
            .iter()
            .all(|&(x, y)| {
                let (lat, lon) = crs.to_wgs84(x, y);
                (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
            }),
        };
        if !valid_xy {
            return Err(geometry::invalid_geometry(
                "EPT coordinates exceed supported CRS domain",
            ));
        }
        Ok(crs)
    }

    /// Edge of the octree cube in CRS units (the larger of the X and Y extents).
    pub(super) fn cube_size(&self) -> f64 {
        (self.bounds[3] - self.bounds[0]).max(self.bounds[4] - self.bounds[1])
    }

    /// Deepest octree level worth fetching for a target ground resolution.
    ///
    /// Node point spacing is approximately `cube_size / (span * 2^depth)`, so
    /// the depth that first resolves `resolution_m` is the useful floor. Going
    /// deeper only multiplies requests without adding detail the raster can
    /// represent.
    pub(super) fn depth_for_resolution(
        &self,
        resolution_m: f64,
        crs: SourceCrs,
        frame: &LocalFrame,
    ) -> u32 {
        let ratio = nominal_spacing_m(self, crs, frame, 0) / resolution_m;
        if ratio <= 1.0 {
            return 0;
        }
        (ratio.log2().ceil() as u32).min(21)
    }
}

/// One octree node's identity within the EPT hierarchy.
#[derive(Clone, Copy, Debug)]
pub(super) struct EptNode {
    pub(super) depth: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) z: u32,
}

impl EptNode {
    /// Parses `depth-x-y-z`; `None` unless exactly four numbers with depth at most 21 and each
    /// coordinate inside that depth's grid.
    pub(super) fn parse(key: &str) -> Option<Self> {
        let mut parts = key.split('-');
        let depth = parts.next()?.parse().ok()?;
        let x = parts.next()?.parse().ok()?;
        let y = parts.next()?.parse().ok()?;
        let z = parts.next()?.parse().ok()?;
        if parts.next().is_some() || depth > 21 || [x, y, z].iter().any(|&v| v >= (1_u32 << depth))
        {
            return None;
        }
        Some(Self { depth, x, y, z })
    }

    pub(super) fn key(&self) -> String {
        format!("{}-{}-{}-{}", self.depth, self.x, self.y, self.z)
    }

    /// Local-frame bounding box of this node, obtained by reprojecting its
    /// corners. Conformal projections keep a node's footprint compact, so the
    /// corner hull is a sound conservative bound at these scales.
    pub(super) fn local_bounds(
        &self,
        header: &EptHeader,
        crs: SourceCrs,
        frame: &LocalFrame,
    ) -> (f64, f64, f64, f64) {
        // `parse` caps depth at 21; the min only keeps the shift defined for hand-built nodes.
        let size = header.cube_size() / (1u64 << self.depth.min(31)) as f64;
        let node_min_x = header.bounds[0] + self.x as f64 * size;
        let node_min_y = header.bounds[1] + self.y as f64 * size;

        // A very broad source node can cross the projection's antipode. Its
        // additive samples still matter; a conservative world-size envelope
        // avoids collapsing -180/+180 onto one narrow edge.
        let (south, west) = crs.to_wgs84(node_min_x, node_min_y);
        let (north, east) = crs.to_wgs84(node_min_x + size, node_min_y + size);
        // 20.1 Mm is just beyond half the equatorial circumference: effectively "everywhere".
        if (east - west).abs() > 120.0 || (north - south).abs() > 120.0 {
            return (-20_100_000.0, 20_100_000.0, -20_100_000.0, 20_100_000.0);
        }

        let mut bounds = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for (dx, dy) in [
            (0.0, 0.0),
            (1.0, 0.0),
            (0.0, 1.0),
            (1.0, 1.0),
            (0.5, 0.0),
            (0.5, 1.0),
            (0.0, 0.5),
            (1.0, 0.5),
        ] {
            let (lat, lon) = crs.to_wgs84(node_min_x + dx * size, node_min_y + dy * size);
            let (x, y) = frame.forward(lat, lon);
            bounds.0 = bounds.0.min(x);
            bounds.1 = bounds.1.max(x);
            bounds.2 = bounds.2.min(y);
            bounds.3 = bounds.3.max(y);
        }
        bounds
    }

    /// Whether this node touches any requested polygon.
    ///
    /// Testing the actual rings, rather than their envelopes, preserves EPT's
    /// spatial selectivity for a diagonal RF corridor. The node payload remains
    /// the retrieval unit, but nodes wholly outside the corridor are not fetched.
    pub(super) fn overlaps_any(
        &self,
        header: &EptHeader,
        crs: SourceCrs,
        frame: &LocalFrame,
        rings: &[Vec<(f64, f64)>],
    ) -> bool {
        let bounds = self.local_bounds(header, crs, frame);
        rings
            .iter()
            .any(|ring| geometry::ring_meets_box(ring, bounds))
    }
}

/// What makes an octree node worth downloading: where it has to land and how
/// deep the walk is allowed to go.
#[derive(Clone, Copy)]
struct NodeQuery<'a> {
    header: &'a EptHeader,
    crs: SourceCrs,
    frame: &'a LocalFrame,
    /// This request's polygons in its exact construction frame.
    rings: &'a [Vec<(f64, f64)>],
    max_depth: u32,
    mirrors: Option<&'a [crate::engine::geodata_sources::MirrorEndpoint]>,
}

/// Outcome of one hierarchy walk at a fixed depth: `(key, point count)` pairs in shallow-first
/// order, or the news that the walk went over [`MAX_NODES`].
enum NodeCollection {
    WithinBudget(Vec<(String, u64)>),
    OverBudget { nodes_at_least: usize },
}

/// Selected `(key, point count)` pairs plus the fallback record if the depth was relaxed.
type NodeWalkResult = (Vec<(String, u64)>, Option<NodeBudgetFallback>);

/// Walks the EPT hierarchy, following sub-page pointers, and collects the keys
/// of populated nodes that overlap the crop.
///
/// A hierarchy entry whose value is negative is *not* a point count: it means
/// the subtree continues in `ept-hierarchy/{key}.json`. Parsing the hierarchy
/// as unsigned therefore fails on the first such entry and silently yields no
/// nodes at all, which reads downstream as "this area has no LiDAR".
///
/// Returns `OverBudget` as soon as the walk exceeds [`MAX_NODES`].
/// That is a statement about this depth rather than about the request:
/// the caller answers it by walking one level shallower, not by giving up.
/// Blocking network I/O (cached on disk); worker threads only.
fn collect_nodes(
    client: &reqwest::blocking::Client,
    base_url: &str,
    query: &NodeQuery<'_>,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<NodeCollection> {
    let &NodeQuery {
        header,
        crs,
        frame,
        rings,
        max_depth,
        mirrors,
    } = query;
    let mut nodes = Vec::new();
    let mut selected = HashSet::new();
    let mut visited_pages = HashSet::new();
    let mut pending = vec!["0-0-0-0".to_string()];

    while let Some(page) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        if !visited_pages.insert(page.clone()) {
            continue;
        }
        if visited_pages.len() > MAX_NODES || pending.len() > MAX_NODES {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "EPT hierarchy page limit exceeded",
            ));
        }
        let url = format!("{base_url}ept-hierarchy/{page}.json");
        let entries: HashMap<String, i64> = fetch_dataset_document_with_mirrors(
            client, base_url, &page, &url, geo_bounds, cancel, mirrors,
        )?;

        for (key, count) in entries {
            let Some(node) = EptNode::parse(&key) else {
                return Err(geometry::invalid_geometry("invalid EPT node identity"));
            };
            if node.depth > max_depth || !node.overlaps_any(header, crs, frame, rings) {
                continue;
            }
            if count < 0 {
                pending.push(node.key());
            } else if count > 0 && selected.insert(node.key()) {
                nodes.push((node.key(), count as u64));
                if nodes.len() > MAX_NODES {
                    return Ok(NodeCollection::OverBudget {
                        nodes_at_least: nodes.len(),
                    });
                }
            }
        }
    }

    // Shallow levels first: an EPT octree is additive, so coarse nodes supply
    // the fallback samples that deeper ones refine.
    nodes.sort_by_key(|(key, _)| EptNode::parse(key).map(|n| (n.depth, n.x, n.y, n.z)));
    Ok(NodeCollection::WithinBudget(nodes))
}

/// How many octree levels a walk may give up to fit inside [`MAX_NODES`].
///
/// Each level doubles the point spacing and quarters the node count, so three
/// buys a sixty-four-fold larger area. A long link answered from a somewhat
/// sparser point cloud — gap filling closes the difference — is worth far more
/// to a planner than a link that refuses to evaluate at all, which is what the
/// fixed budget used to deliver.
const MAX_DEPTH_RELAXATION: u32 = 3;

/// Collects the nodes for a crop set, coarsening the walk one octree level at a time (at most
/// [`MAX_DEPTH_RELAXATION`] levels) until it fits [`MAX_NODES`]. The `Option` is `Some` when it
/// had to coarsen. Errors if even the coarsest allowed depth is over budget.
fn collect_nodes_within_budget(
    client: &reqwest::blocking::Client,
    base_url: &str,
    mut query: NodeQuery<'_>,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<NodeWalkResult> {
    let requested_depth = query.max_depth;
    let floor = requested_depth.saturating_sub(MAX_DEPTH_RELAXATION);
    let mut requested_nodes_at_least = None;
    loop {
        match collect_nodes(client, base_url, &query, geo_bounds, cancel)? {
            NodeCollection::WithinBudget(nodes) => {
                let fallback = requested_nodes_at_least.map(|nodes_at_least| NodeBudgetFallback {
                    requested_depth,
                    selected_depth: query.max_depth,
                    requested_nodes_at_least: nodes_at_least,
                    selected_nodes: nodes.len(),
                    requested_spacing_m: nominal_spacing_m(
                        query.header,
                        query.crs,
                        query.frame,
                        requested_depth,
                    ),
                    selected_spacing_m: nominal_spacing_m(
                        query.header,
                        query.crs,
                        query.frame,
                        query.max_depth,
                    ),
                });
                return Ok((nodes, fallback));
            }
            NodeCollection::OverBudget { nodes_at_least } => {
                requested_nodes_at_least.get_or_insert(nodes_at_least);
            }
        }
        if query.max_depth <= floor {
            return Err(SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!(
                    "the requested LiDAR area still needs more than {MAX_NODES} EPT nodes \
                     {MAX_DEPTH_RELAXATION} levels below the requested resolution; \
                     reduce the surface context or shorten the link"
                ),
            ));
        }
        query.max_depth -= 1;
    }
}

/// Nominal horizontal spacing in the spherical ground metric used by LocalFrame.
/// Angular data uses the longer axis; Mercator uses latitude at the scene
/// origin; UTM samples scale over the dataset domain. Bearing cannot change it.
fn nominal_spacing_m(header: &EptHeader, crs: SourceCrs, frame: &LocalFrame, depth: u32) -> f64 {
    let scale = match crs {
        // Use the larger of the two angular axes; latitude is never shorter
        // than longitude in the spherical metric used by LocalFrame.
        SourceCrs::Wgs84 => 6_371_008.8 * std::f64::consts::PI / 180.0,
        SourceCrs::WebMercator => frame.origin_lat.to_radians().cos().abs() * 6_371_008.8 / WGS84_A,
        SourceCrs::Utm { .. } | SourceCrs::Epsg(_) => {
            // Bound local scale over the source's XY domain. Distances (not a
            // rotated envelope) preserve scale under corridor bearing changes.
            let mut scale: f64 = 0.0;
            for u in [0.0, 0.5, 1.0] {
                for v in [0.0, 0.5, 1.0] {
                    let x = header.bounds[0] + (header.bounds[3] - header.bounds[0]) * u;
                    let y = header.bounds[1] + (header.bounds[4] - header.bounds[1]) * v;
                    let (lat, lon) = crs.to_wgs84(x, y);
                    for (dx, dy) in [(1.0, 0.0), (0.0, 1.0)] {
                        let (b_lat, b_lon) = crs.to_wgs84(x + dx, y + dy);
                        scale = scale.max(crate::engine::terrain::haversine_distance_m(
                            lat, lon, b_lat, b_lon,
                        ));
                    }
                }
            }
            scale
        }
    };
    header.cube_size() * scale / (header.span as f64 * 2_f64.powi(depth as i32))
}

/// Reports an on-demand quality reduction once for each dataset/depth pair.
/// A planned network reports the same information in its preflight summary;
/// this path covers one-off calculations that do not make a network plan.
fn report_budget_fallback(base_url: &str, fallback: &NodeBudgetFallback) {
    static REPORTED: OnceLock<Mutex<HashSet<(String, u32, u32)>>> = OnceLock::new();
    let reported = REPORTED.get_or_init(|| Mutex::new(HashSet::new()));
    let key = (
        base_url.to_string(),
        fallback.requested_depth,
        fallback.selected_depth,
    );
    if !reported
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key)
    {
        return;
    }

    eprintln!(
        "[LiDAR] {base_url}: requested depth {} (~{:.1} m EPT spacing) needs at least {} \
         nodes; using {} nodes at depth {} (~{:.1} m) to stay within the {MAX_NODES}-node \
         budget. Reduce the surface footprint/context for finer input detail.",
        fallback.requested_depth,
        fallback.requested_spacing_m,
        fallback.requested_nodes_at_least,
        fallback.selected_nodes,
        fallback.selected_depth,
        fallback.selected_spacing_m,
    );
}

/// The crop's local-frame corners as geographic bounds, so the Downloads window
/// can place a LiDAR fetch on the map like any terrain tile.
pub(super) fn geographic_bounds(
    frame: &LocalFrame,
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
) -> crate::engine::terrain::RasterBounds {
    geometry::geographic_bounds(
        frame,
        [
            (min_x, min_y),
            (min_x, max_y),
            (max_x, min_y),
            (max_x, max_y),
        ],
    )
}

/// Reads one immutable dataset document, from disk when it has been seen.
///
/// Small individually, but there is one header plus a hierarchy page per octree
/// branch for every crop built, and a neighbourhood produces dozens of crops.
/// A failure to cache is not a failure to fetch.
#[cfg(test)]
pub(super) fn fetch_dataset_document<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    url: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
) -> SurfaceResult<T> {
    let mirrors = super::super::mirrors::configured_for(base_url);
    fetch_dataset_document_with_mirrors(
        client,
        base_url,
        name,
        url,
        geo_bounds,
        &AtomicBool::new(false),
        mirrors.as_deref(),
    )
}
pub(super) const MAX_EPT_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
pub(super) fn read_dataset_document(
    path: &Path,
    cancel: &AtomicBool,
) -> SurfaceResult<Option<Vec<u8>>> {
    use std::io::Read;
    if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let mut input = match std::fs::File::open(path) {
        Ok(input) => input,
        Err(_) => return Ok(None),
    };
    let length = input
        .metadata()
        .map_err(|error| SurfaceError::new(SurfaceErrorCode::PdalFailed, error.to_string()))?
        .len();
    if length == 0 {
        return Ok(None);
    }
    if length > MAX_EPT_DOCUMENT_BYTES as u64 {
        return Err(memory::too_large(
            "cached EPT metadata exceeds bounded document allowance",
        ));
    }
    let mut bytes = Vec::new();
    memory::reserve_encoded(&mut bytes, length as usize, MAX_EPT_DOCUMENT_BYTES)?;
    let mut scratch = [0; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active()
        {
            return Err(SurfaceError::canceled());
        }
        let read = input
            .read(&mut scratch)
            .map_err(|error| SurfaceError::new(SurfaceErrorCode::PdalFailed, error.to_string()))?;
        if read == 0 {
            break;
        }
        memory::reserve_encoded(&mut bytes, read, MAX_EPT_DOCUMENT_BYTES)?;
        bytes.extend_from_slice(&scratch[..read]);
    }
    Ok(Some(bytes))
}
fn fetch_dataset_document_with_mirrors<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    url: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
    mirrors: Option<&[crate::engine::geodata_sources::MirrorEndpoint]>,
) -> SurfaceResult<T> {
    let relative = url.strip_prefix(base_url).unwrap_or(url);
    let urls = super::super::mirrors::asset_urls(base_url, relative, mirrors);
    fetch_dataset_document_urls_cancellable(client, base_url, name, &urls, geo_bounds, cancel)
}

/// Uses already rendered transport URLs while retaining the canonical cache identity.
#[cfg(test)]
pub(super) fn fetch_dataset_document_urls<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    urls: &[String],
    geo_bounds: crate::engine::terrain::RasterBounds,
) -> SurfaceResult<T> {
    fetch_dataset_document_urls_cancellable(
        client,
        base_url,
        name,
        urls,
        geo_bounds,
        &AtomicBool::new(false),
    )
}
fn fetch_dataset_document_urls_cancellable<T: serde::de::DeserializeOwned>(
    _client: &reqwest::blocking::Client,
    base_url: &str,
    name: &str,
    urls: &[String],
    geo_bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
) -> SurfaceResult<T> {
    let path = super::super::cache::dataset_document_path(base_url, name);
    if let Some(path) = path.as_ref()
        && let Some(bytes) = read_dataset_document(path, cancel)?
        && !bytes.is_empty()
        && let Ok(value) = serde_json::from_slice::<T>(&bytes)
    {
        crate::engine::disk_cache::touch(path);
        return Ok(value);
    }

    let flight_key = format!("doc:{base_url}:{name}");
    let bytes = super::super::cache::ASSET_COORDINATOR.coordinate(&flight_key, cancel, || {
        if let Some(path) = path.as_ref()
            && let Some(bytes) = read_dataset_document(path, cancel)?
            && !bytes.is_empty()
            && serde_json::from_slice::<T>(&bytes).is_ok()
        {
            return Ok(bytes);
        }
        let bytes = super::super::mirrors::fetch_first(urls, |url| {
            struct Interest<'a> {
                cancel: &'a AtomicBool,
                task: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
                generation: u64,
            }
            impl super::super::control::TransferInterest for Interest<'_> {
                fn is_interested(&self) -> bool {
                    !self.cancel.load(Ordering::Acquire)
                        && self
                            .task
                            .as_ref()
                            .is_none_or(|flag| flag.load(Ordering::Acquire) == 1)
                }
                fn download_generation(&self) -> u64 {
                    self.generation
                }
            }
            let interest = Interest {
                cancel,
                task: crate::engine::download_tracker::current_task_cancellation(),
                generation: crate::engine::download_tracker::current_download_generation(),
            };
            let body = super::super::net::controlled::tracked_get_controlled(
                &super::super::net::controlled::TransferRequest {
                    url,
                    download_type: "LiDAR index",
                    bounds: geo_bounds,
                    resolution: "metadata",
                    error_code: SurfaceErrorCode::PdalFailed,
                    timeout: std::time::Duration::from_secs(120),
                    max_response_bytes: MAX_EPT_DOCUMENT_BYTES,
                },
                &interest,
            )?;
            let mut bytes = Vec::new();
            memory::admit_bytes(body.as_slice().len() as u64 * 2 + memory::ENCODED_IO_BYTES)?;
            bytes
                .try_reserve_exact(body.as_slice().len())
                .map_err(|error| memory::too_large(error.to_string()))?;
            bytes.extend_from_slice(body.as_slice());
            // HTTP success can still be an error page or incompatible document. Keep it
            // outside the canonical cache and let failover try the next endpoint.
            serde_json::from_slice::<T>(&bytes).map_err(|error| {
                super::super::net::health_source("LiDAR index", url)
                    .with_bounds(geo_bounds)
                    .reject_delivered_data();
                SurfaceError::new(
                    SurfaceErrorCode::PdalFailed,
                    format!("could not parse {url}: {error}"),
                )
            })?;
            Ok(bytes)
        })?;
        if let Some(path) = path.as_ref() {
            let _ = super::super::cache::write_bytes_atomically(path, &bytes);
        }
        Ok(bytes)
    })?;

    let value = serde_json::from_slice::<T>(&bytes).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("could not parse {base_url}{name}: {error}"),
        )
    })?;

    Ok(value)
}

/// [`fetch_tile_candidate`] returning only the bytes, always allowing a cache hit.
#[cfg(test)]
pub(super) fn fetch_tile(
    client: &reqwest::blocking::Client,
    base_url: &str,
    key: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    resolution_label: &str,
    batch: Option<&super::super::net::TrackedBatch>,
) -> SurfaceResult<Vec<u8>> {
    fetch_tile_candidate(
        client,
        base_url,
        key,
        geo_bounds,
        resolution_label,
        batch,
        TileFetchPolicy {
            bypass_cache: false,
            mirrors: super::super::mirrors::configured_for(base_url).as_deref(),
            cancel: None,
            require_cache: false,
        },
    )
    .map(|candidate| candidate.bytes)
}

/// Returns one provider tile, from disk when it has been seen before.
///
/// Crops are per request while tiles are per dataset, so overlapping requests —
/// a node blob, its neighbour's, and the corridor between them — are built from
/// largely the same tiles. Re-fetching them for every crop is the single
/// largest avoidable cost in a cold run, and it is the same bytes every time:
/// the provider's tiles are immutable, addressed by a content key.
///
/// A cache miss that cannot be written still returns the downloaded bytes. A
/// tile store that is full or unwritable should slow the next run down, not
/// fail this one. (A tile refused by the point-cloud cache budget is the exception:
/// that is `SurfaceTooLarge`.) `bypass_cache` skips the read, for the retry after a corrupt
/// cached copy. Blocking; worker threads only.
pub(super) struct TileFetchPolicy<'a> {
    pub(super) bypass_cache: bool,
    pub(super) mirrors: Option<&'a [crate::engine::geodata_sources::MirrorEndpoint]>,
    pub(super) cancel: Option<&'a AtomicBool>,
    pub(super) require_cache: bool,
}

pub(super) fn fetch_tile_candidate(
    _client: &reqwest::blocking::Client,
    base_url: &str,
    key: &str,
    geo_bounds: crate::engine::terrain::RasterBounds,
    resolution_label: &str,
    batch: Option<&super::super::net::TrackedBatch>,
    policy: TileFetchPolicy<'_>,
) -> SurfaceResult<super::super::cache::TileCandidate> {
    let bypass_cache = policy.bypass_cache;
    if !bypass_cache && let Some(candidate) = super::super::cache::read_tile(base_url, key)? {
        return Ok(candidate);
    }
    let flight_key = format!("{base_url}ept-data/{key}.laz");
    let never_canceled = AtomicBool::new(false);
    let asset = super::super::cache::ASSET_COORDINATOR.coordinate_asset(
        &flight_key,
        policy.cancel.unwrap_or(&never_canceled),
        || {
            if !bypass_cache && let Some(candidate) = super::super::cache::read_tile(base_url, key)?
            {
                return Ok(super::super::cache::CoordinatedAsset {
                    bytes: candidate.bytes,
                    persisted: true,
                });
            }
            let urls = super::super::mirrors::asset_urls(
                base_url,
                &format!("ept-data/{key}.laz"),
                policy.mirrors,
            );
            let dl_type = lidar_download_type(None);
            let response = super::super::mirrors::fetch_first(&urls, |url| {
                super::super::net::tile_get(
                    url,
                    &dl_type,
                    geo_bounds,
                    resolution_label,
                    batch,
                    policy.cancel,
                )
            })?;
            // Keep the transport's aggregate byte charge through capacity waits
            // and disk publication, rather than releasing it into unbounded saves.
            let bytes = response.as_slice();
            let path = super::super::cache::tile_path(base_url, key);
            if let Some(batch) = batch {
                batch.activity("Checking local tile inventory / storage capacity");
            }
            let _reservation = path
                .as_ref()
                .map(|path| {
                    crate::engine::disk_cache::reserve_storage(
                        crate::engine::disk_cache::CacheCategory::PointClouds,
                        path,
                        bytes.len() as u64,
                        || {
                            crate::engine::download_tracker::current_task_active()
                                && batch.is_none_or(|batch| batch.is_active())
                                && policy
                                    .cancel
                                    .is_none_or(|flag| !flag.load(Ordering::Acquire))
                        },
                    )
                })
                .transpose()
                .map_err(|error| match error {
                    crate::engine::disk_cache::StorageAdmissionError::Canceled => {
                        SurfaceError::canceled()
                    }
                    crate::engine::disk_cache::StorageAdmissionError::Capacity(error) => {
                        SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, error.to_string())
                    }
                })?;
            // Prefetch stores candidates. Only successful native extraction validates
            // their support; failed decode compare-invalidates this exact payload.
            if let Some(batch) = batch {
                batch.activity("Saving tile and updating local inventory");
            }
            let stored = super::super::cache::store_tile(base_url, key, bytes);
            memory::admit_bytes(
                (response.capacity_bytes() as u64)
                    .saturating_mul(2)
                    .saturating_add(memory::ENCODED_IO_BYTES),
            )?;
            let mut owned = Vec::new();
            memory::reserve_encoded(&mut owned, bytes.len(), super::super::cache::MAX_TILE_BYTES)?;
            owned.extend_from_slice(bytes);
            Ok(super::super::cache::CoordinatedAsset {
                bytes: owned,
                persisted: stored,
            })
        },
    )?;
    if policy.require_cache && !asset.persisted {
        return Err(SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            "Downloaded LiDAR tile could not be saved; check cache access and available disk space",
        ));
    }
    Ok(super::super::cache::TileCandidate::new(asset.bytes, false))
}

/// Client for reads that are index-only. Shorter timeout than a point-cloud
/// fetch because these are small documents and planning should not hang.
fn planning_client() -> SurfaceResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("failed to initialize HTTP client: {error}"),
            )
        })
}

/// The dataset root a node key hangs off, derived from its `ept.json` URL. Always ends in `/`.
pub fn base_url_of(ept_url: &str) -> String {
    if ept_url.ends_with('/') {
        return ept_url.to_string();
    }
    let mut parts: Vec<&str> = ept_url.split('/').collect();
    parts.pop(); // remove ept.json
    format!("{}/", parts.join("/"))
}

/// Names every tile a set of areas needs from one dataset, without fetching any
/// of them.
///
/// Walks one actual request/acquisition, including all of its crop tiles.
/// Cached hierarchy pages can be shared between requests, but each request
/// keeps its independently selected depth and 4096-node budget.
///
/// Reads only the dataset header and hierarchy pages (cached on disk), never point data.
/// Blocking network I/O; worker threads only. The result is frozen and digest-protected.
pub fn plan_tiles(
    ept_url: &str,
    frame: &LocalFrame,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
    cancel: &AtomicBool,
) -> SurfaceResult<PlannedTiles> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if cancel.load(Ordering::Acquire) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let mirrors = super::super::mirrors::configured_for(&base_url_of(ept_url));
    plan_tiles_with_mirrors(ept_url, frame, rings, crops, resolution_m, cancel, mirrors)
}
pub(super) fn plan_tiles_with_mirrors(
    ept_url: &str,
    frame: &LocalFrame,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    resolution_m: f64,
    cancel: &AtomicBool,
    asset_mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
) -> SurfaceResult<PlannedTiles> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    if rings.is_empty() || crops.is_empty() {
        return Err(geometry::invalid_geometry("empty EPT request"));
    }
    let client = planning_client()?;
    let base_url = base_url_of(ept_url);
    // Bounds are only used to label a download in the UI, and planning issues
    // none, so the whole planned area is a fair enough label for the index
    // reads that do happen on a cold cache.
    let geo_bounds = geographic_bounds(frame, union_of(crops));
    let header: EptHeader = fetch_dataset_document_with_mirrors(
        &client,
        &base_url,
        "ept",
        ept_url,
        geo_bounds,
        cancel,
        asset_mirrors.as_deref(),
    )?;
    let crs = header.crs()?;
    let query = NodeQuery {
        header: &header,
        crs,
        frame,
        rings,
        max_depth: header.depth_for_resolution(resolution_m, crs, frame),
        mirrors: asset_mirrors.as_deref(),
    };
    let (keys, budget_fallback) =
        collect_nodes_within_budget(&client, &base_url, query, geo_bounds, cancel)?;
    let point_counts: HashMap<String, u64> = keys.iter().cloned().collect();
    let tiles: Vec<PlannedTile> =
        super::super::plan::unique_in_order(keys.into_iter().map(|(key, _)| key).collect())
            .into_iter()
            .map(|key| {
                let bounds = EptNode::parse(&key)
                    .map(|node| node.local_bounds(&header, crs, frame))
                    // Keys were parsed during the walk, so the fallback is unreachable in
                    // practice; the whole-area box is the safe over-approximation.
                    .unwrap_or(union_of(crops));
                let points = point_counts.get(&key).copied().unwrap_or(0);
                PlannedTile {
                    key,
                    bounds,
                    points,
                }
            })
            .collect();
    let requested_depth = query.max_depth;
    let selected_depth = budget_fallback
        .as_ref()
        .map_or(requested_depth, |b| b.selected_depth);
    let requested_source_spacing_m = nominal_spacing_m(&header, crs, frame, requested_depth);
    let deepest_populated_depth = tiles
        .iter()
        .filter_map(|tile| EptNode::parse(&tile.key).map(|n| n.depth))
        .max();
    let mut detail = SourceDetail {
        dataset: format!("{:x}", sha2::Sha256::digest(base_url.as_bytes())),
        requested_grid_spacing_m: resolution_m,
        requested_depth,
        selected_depth,
        requested_source_spacing_m,
        selected_source_spacing_m: nominal_spacing_m(&header, crs, frame, selected_depth),
        selected_nodes: tiles.len(),
        deepest_populated_depth,
        finest_populated_spacing_m: deepest_populated_depth
            .map(|depth| nominal_spacing_m(&header, crs, frame, depth)),
        // True when even the deepest level the walk may use is coarser than the DSM grid.
        maximum_depth_limited: requested_source_spacing_m > resolution_m,
        budget_fallback: budget_fallback.clone(),
        dependency_digest: crate::engine::coverage_cache::stable_digest(&(
            "metric-ept-v1",
            &base_url,
            &header,
            frame.origin_lat,
            frame.origin_lon,
            frame.bearing_rad,
            rings,
            crops,
            resolution_m,
            requested_depth,
            selected_depth,
            &tiles,
        )),
    };
    if header.srs.horizontal.as_deref().is_none_or(str::is_empty) {
        detail.dependency_digest = crate::engine::coverage_cache::stable_digest(&(
            detail.dependency_digest,
            crs,
            &header.srs.wkt,
        ));
    }
    if !detail.valid() {
        return Err(geometry::invalid_geometry("invalid EPT metric detail"));
    }
    let integrity = crate::engine::coverage_cache::stable_digest(&(
        &tiles,
        &detail,
        &budget_fallback,
        &asset_mirrors,
        1.0_f64,
    ));
    Ok(PlannedTiles {
        integrity,
        tiles,
        budget_fallback,
        detail,
        base_url,
        asset_mirrors,
        frame: *frame,
        rings: rings.to_vec(),
        crops: crops.to_vec(),
        crs,
        vertical_scale_m: 1.0,
    })
}

/// A tile the walk found, with the local-frame box it covers.
///
/// The box is carried out of the walk rather than recomputed later because
/// working it out needs the dataset header and CRS, which only the walk has in
/// hand. It is what lets a plan say which request wanted which tile.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlannedTile {
    /// EPT node key, `depth-x-y-z`.
    pub key: String,
    /// `(min_x, max_x, min_y, max_y)` in the plan's local frame, metres.
    pub bounds: (f64, f64, f64, f64),
    /// Point count declared by the EPT hierarchy, before LAZ compression.
    pub points: u64,
}

/// The smallest box containing every planned area, for labelling only. For an empty slice the
/// result is the inverted `(MAX, MIN, MAX, MIN)` sentinel, so callers reject empty crops first.
pub(super) fn union_of(crops: &[(f64, f64, f64, f64)]) -> (f64, f64, f64, f64) {
    crops.iter().fold(
        (f64::MAX, f64::MIN, f64::MAX, f64::MIN),
        |acc, &(min_x, max_x, min_y, max_y)| {
            (
                acc.0.min(min_x),
                acc.1.max(max_x),
                acc.2.min(min_y),
                acc.3.max(max_y),
            )
        },
    )
}

pub(crate) enum TileFetchProgress {
    Ready(String),
    Unavailable(SurfaceError),
    /// Flush throttled readiness while other transfers remain silent.
    Idle,
}

/// Receives completion messages on the owning worker, so slow peers cannot hold
/// back readiness. The finite channel bounds unconsumed outcomes.
pub(super) fn stream_tile_results<T: Sync>(
    tiles: &[T],
    fetch: impl Fn(&T) -> SurfaceResult<String> + Sync + Send,
    mut report: impl FnMut(TileFetchProgress),
) -> SurfaceResult<usize> {
    let policy = crate::engine::download_tracker::current_download_policy();
    let task = crate::engine::download_tracker::current_task_cancellation();
    let abort = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::sync_channel(FETCH_BATCH);
        let abort = &abort;
        scope.spawn(move || {
            tiles.par_iter().for_each(|tile| {
                if abort.load(Ordering::Acquire) {
                    return;
                }
                let work = || {
                    crate::engine::download_tracker::with_download_policy(policy, || fetch(tile))
                };
                let result = if let Some(task) = task.clone() {
                    crate::engine::download_tracker::with_task_cancellation(task, work)
                } else {
                    work()
                };
                let _ = send.send(result);
            });
        });
        let mut ready = 0;
        let mut fatal = None;
        loop {
            let result = match receive.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(result) => result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    report(TileFetchProgress::Idle);
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match result {
                Ok(key) => {
                    ready += 1;
                    report(TileFetchProgress::Ready(key));
                }
                Err(error) if super::super::report::fatal(&error) => {
                    abort.store(true, Ordering::Release);
                    fatal.get_or_insert(error);
                }
                Err(error) => report(TileFetchProgress::Unavailable(error)),
            }
        }
        fatal.map_or(Ok(ready), Err)
    })
}

/// Downloads named tiles into the store without building anything from them.
///
/// The plan already knows which tiles are missing, so fetching them as one
/// phase gives a run a total it can report against and lets the whole download
/// be paused, resumed or refused as a unit. Every surface built afterwards
/// reads from disk, so the network cost of a run is paid here, once.
///
/// A tile that fails on its own is not fatal: an acquisition can stop part-way,
/// and the surface build behind this still checks it ended up with data. A
/// *refusal* — offline, or canceled — is fatal, because carrying on would
/// quietly build surfaces out of whatever happened to arrive.
///
/// Returns how many tiles arrived; `on_batch` receives each ready key immediately.
/// Blocking; worker threads only. This path reads the live header, unlike
/// `warm_planned_tiles_progress`.
pub fn warm_tiles(
    base_url: &str,
    keys: &[String],
    frame: &LocalFrame,
    bounds: crate::engine::terrain::RasterBounds,
    cancel: &AtomicBool,
    download_generation: Option<u64>,
    mut on_batch: impl FnMut(&[String]),
) -> SurfaceResult<usize> {
    frame.validate()?;
    if keys.iter().any(|key| EptNode::parse(key).is_none()) {
        return Err(geometry::invalid_geometry("invalid EPT dependency key"));
    }
    if keys.is_empty() {
        return Ok(0);
    }
    let asset_mirrors = super::super::mirrors::configured_for(base_url);
    let client = planning_client()?;
    let ept_url = format!("{base_url}ept.json");
    let header: EptHeader = fetch_dataset_document_with_mirrors(
        &client,
        base_url,
        "ept",
        &ept_url,
        bounds,
        cancel,
        asset_mirrors.as_deref(),
    )?;
    let crs = header.crs()?;

    // One progress entry for the whole phase rather than thousands of tiles.
    let batch_type = lidar_download_type(Some("prefetch"));
    let tracker = match download_generation {
        Some(generation) => super::super::net::TrackedBatch::new_for_generation(
            &batch_type,
            bounds,
            "1 m LiDAR grid",
            generation,
        ),
        None => super::super::net::TrackedBatch::new(&batch_type, bounds, "1 m LiDAR grid"),
    }
    .ok_or_else(super::super::net::refuse_start)?;

    stream_tile_results(
        keys,
        |key| {
            if cancel.load(Ordering::Acquire) || !tracker.is_active() {
                return Err(SurfaceError::canceled());
            }
            let tile_bounds = EptNode::parse(key)
                .map(|node| geographic_bounds(frame, node.local_bounds(&header, crs, frame)))
                .unwrap_or(bounds);
            fetch_tile_candidate(
                &client,
                base_url,
                key,
                tile_bounds,
                "1 m LiDAR grid",
                Some(tracker.as_ref()),
                TileFetchPolicy {
                    bypass_cache: false,
                    mirrors: asset_mirrors.as_deref(),
                    cancel: Some(cancel),
                    require_cache: true,
                },
            )
            .map(|_| key.clone())
        },
        |event| {
            if let TileFetchProgress::Ready(key) = event {
                on_batch(&[key]);
            }
        },
    )
}

/// Fetches frozen dependencies without consulting mutable header/hierarchy files.
///
/// Only tiles in both `keys` and the plan are fetched. Returns the count fetched and reports
/// each completion through `progress`. `generation` defaults to the caller's current download
/// generation, so a Cancel All after planning stops the fetch. Worker threads only.
pub(crate) fn warm_planned_tiles_progress(
    plan: &PlannedTiles,
    keys: &[String],
    cancel: &AtomicBool,
    generation: Option<u64>,
    mut progress: impl FnMut(TileFetchProgress),
) -> SurfaceResult<usize> {
    plan.validate_integrity()?;
    if keys.is_empty() {
        return Ok(0);
    }
    let client = planning_client()?;
    let bounds = geographic_bounds(&plan.frame, union_of(&plan.crops));
    let label = format!(
        "{:.1} m grid; ~{:.1} m EPT",
        plan.detail.requested_grid_spacing_m, plan.detail.selected_source_spacing_m
    );
    let generation =
        generation.unwrap_or_else(crate::engine::download_tracker::current_download_generation);
    let batch_type = lidar_download_type(Some("prefetch"));
    let tracker = super::super::net::current_transfer_batch()
        .or_else(|| {
            super::super::net::TrackedBatch::new_for_generation(
                &batch_type,
                bounds,
                &label,
                generation,
            )
        })
        .ok_or_else(super::super::net::refuse_start)?;
    let wanted: HashSet<_> = keys.iter().collect();
    let tiles: Vec<_> = plan
        .tiles
        .iter()
        .filter(|tile| wanted.contains(&tile.key))
        .collect();
    stream_tile_results(
        &tiles,
        |tile| {
            if cancel.load(Ordering::Acquire) || !tracker.is_active() {
                return Err(SurfaceError::canceled());
            }
            fetch_tile_candidate(
                &client,
                &plan.base_url,
                &tile.key,
                geographic_bounds(&plan.frame, tile.bounds),
                &label,
                Some(tracker.as_ref()),
                TileFetchPolicy {
                    bypass_cache: false,
                    mirrors: plan.asset_mirrors.as_deref(),
                    cancel: Some(cancel),
                    require_cache: true,
                },
            )
            .map(|_| tile.key.clone())
        },
        |event| {
            match &event {
                TileFetchProgress::Unavailable(_) => {
                    tracker.activity("Tile unavailable; continuing remaining tiles")
                }
                TileFetchProgress::Ready(_) => {
                    tracker.activity("Tile saved; fetching remaining tiles")
                }
                TileFetchProgress::Idle => {}
            }
            progress(event);
        },
    )
}

/// Streams an EPT dataset over HTTP and extracts one DSM/DTM pair per crop.
///
/// The crops are the tiles the request was cut into, not its envelope. A long
/// diagonal link therefore downloads and rasterizes its corridor rather than the
/// far larger square that contains it.
///
/// Blocking; worker threads only. See [`build_surfaces_from_ept_url`] for the report variant.
pub fn extract_surfaces_from_ept_url(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<Vec<SurfacePair>> {
    build_surfaces_from_ept_url(ept_url, frame, resolution_m, rings, crops, cancel)
        .map(|build| build.pairs)
}

/// One native pass per candidate, and at most one online replacement of a
/// corrupt cached candidate. Nothing is ingested until its whole node succeeds.
pub fn build_surfaces_from_ept_url(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    build_surfaces_from_ept_url_for_generation(
        ept_url,
        frame,
        resolution_m,
        rings,
        crops,
        cancel,
        crate::engine::download_tracker::current_download_generation(),
    )
}

/// [`build_surfaces_from_ept_url`] pinned to a Cancel All `generation`; a stale one is
/// `Canceled` before any network work.
pub fn build_surfaces_from_ept_url_for_generation(
    ept_url: &str,
    frame: &LocalFrame,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    if !crate::engine::download_tracker::is_cancel_generation_current(generation) {
        return Err(SurfaceError::canceled());
    }
    let plan = crate::engine::download_tracker::with_download_generation(generation, || {
        plan_tiles(ept_url, frame, rings, crops, resolution_m, cancel)
    })?;
    build_surfaces_from_plan(&plan, cancel, generation)
}

/// Builds surfaces from an already frozen plan, reading tiles from disk and fetching any that
/// are missing. Reserves build memory first, then gap-fills the pairs. A node that fails alone
/// is recorded in the report and its area marked as failed source; only fatal errors abort.
/// Blocking and CPU-heavy; worker threads only.
pub fn build_surfaces_from_plan(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    runtime::with_build_reservation(cancel, || {
        let build = runtime::install(cancel, || {
            build_surfaces_from_plan_inner(plan, cancel, generation)
        })?;
        runtime::finish_build(build, cancel)
    })
}

fn build_surfaces_from_plan_inner(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
) -> SurfaceResult<SurfaceBuild> {
    plan.validate_integrity()?;
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled());
    }
    memory::WorkingSet::for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?.admit()?;
    let mut pairs = surface_pairs_for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?;
    let report = ingest_surfaces_from_plan(plan, cancel, generation, &mut pairs)?;
    Ok(SurfaceBuild { pairs, report })
}

/// Appends one frozen EPT selection to an acquisition's unfinished shared surfaces.
/// The caller finishes only after every intersecting tile/root has contributed.
pub(super) fn ingest_surfaces_from_plan(
    plan: &PlannedTiles,
    cancel: &AtomicBool,
    generation: u64,
    pairs: &mut [SurfacePair],
) -> SurfaceResult<super::super::report::SurfaceBuildReport> {
    plan.validate_integrity()?;
    use super::super::report::{FailedNode, FailureStage, SurfaceBuildReport, fatal};
    let frame = &plan.frame;
    let rings = &plan.rings;
    let crops = &plan.crops;
    let crs = plan.crs;
    let resolution_m = plan.detail.requested_grid_spacing_m;
    let base_url = &plan.base_url;
    let check = || {
        if cancel.load(Ordering::Relaxed)
            || !crate::engine::download_tracker::current_task_active()
            || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check()?;
    let mut report = SurfaceBuildReport::default();
    if crops.is_empty() {
        return Ok(report);
    }
    let working = memory::WorkingSet::for_crops(&plan.crops, plan.detail.requested_grid_spacing_m)?;
    let metadata = memory::add(
        plan.retained_bytes().saturating_mul(2),
        memory::mul(plan.tiles.len(), 2048)?,
    )?;
    memory::admit_bytes(memory::add(working.peak, metadata)?)?;
    let candidate_available =
        memory::available().saturating_sub(memory::add(working.ingest_held, metadata)?);
    let client = planning_client()?;
    let geo_bounds = geographic_bounds(frame, union_of(crops));
    let resolution_label = format!("{resolution_m:.1} m LiDAR grid");
    if let Some(fallback) = &plan.budget_fallback {
        report_budget_fallback(base_url, fallback);
    }
    report.selected_nodes = plan.tiles.len() as u64;
    report
        .failed_nodes
        .try_reserve_exact(plan.tiles.len())
        .map_err(|error| SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, error.to_string()))?;
    let mut journal = memory::NodeJournal::new(pairs)?;
    let batch_type = lidar_download_type(Some("batch"));
    let batch_tracker = super::super::net::TrackedBatch::new_for_generation(
        &batch_type,
        geo_bounds,
        &resolution_label,
        generation,
    );
    let _batch_leases =
        super::super::cache::lease_tiles(base_url, plan.tiles.iter().map(|tile| tile.key.as_str()));
    // Independent readers share the configured CPU pool and remaining memory.
    // Fewer than two admitted readers keeps the streaming journal path.
    let workers = runtime::current_config().workers;
    let mut pending = std::collections::VecDeque::new();
    // Parallel staging is byte-bounded separately from the retained journal.
    // Large nodes keep the original chunk/journal path without partial commits.
    for (number, tile) in plan.tiles.iter().enumerate() {
        check()?;
        let mut staged_corruption = false;
        // `pending` holds outcomes of the current wave for the tiles that follow this one.
        let slots = compiler::cpu::decode_wave_width(
            workers,
            candidate_available,
            plan.tiles.len() - number,
        );
        if slots >= 2 && pending.is_empty() {
            let end = number + slots;
            pending.extend(compiler::cpu::decode_wave(compiler::cpu::DecodeWave {
                plan,
                tiles: &plan.tiles[number..end],
                pairs,
                client: &client,
                batch: batch_tracker.as_deref(),
                allowance: candidate_available / slots as u64,
                cancel,
                generation,
            })?);
        }
        if let Some(outcome) = pending.pop_front() {
            match outcome {
                compiler::cpu::NodeOutcome::Complete {
                    aggregate,
                    recovered,
                } => {
                    check()?;
                    let accepted = aggregate.accepted;
                    aggregate.commit_cancellable(pairs, cancel)?;
                    check()?;
                    report.decoded_nodes += 1;
                    report.empty_nodes += u64::from(accepted == 0);
                    report.accepted_points = report.accepted_points.saturating_add(accepted);
                    report.recovered_nodes += u64::from(recovered);
                    report.cache_corruptions += u64::from(recovered);
                    continue;
                }
                compiler::cpu::NodeOutcome::Failed(failure, corrupted) => {
                    report.cache_corruptions += u64::from(corrupted);
                    for pair in pairs.iter_mut() {
                        pair.mark_failed_region(tile.bounds, cancel)?;
                    }
                    report.failed_nodes.push(failure);
                    continue;
                }
                compiler::cpu::NodeOutcome::Sequential { corrupted } => {
                    staged_corruption = corrupted;
                    report.cache_corruptions += u64::from(corrupted);
                }
            }
        }
        let key = &tile.key;
        let bounds = tile.bounds;
        let tile_bounds = geographic_bounds(frame, bounds);
        let _lease = super::super::cache::lease_tile(base_url, key);
        let mut cached_corruption = staged_corruption;
        for attempt in 1..=2 {
            check()?;
            let mut stage = FailureStage::Fetch;
            let mut candidate_identity = None;
            let mut cached = false;
            journal.begin(pairs);
            let pending_bytes = pending.len() as u64 * compiler::cpu::AGGREGATE_BYTES;
            let result: SurfaceResult<u64> =
                memory::with_available(candidate_available.saturating_sub(pending_bytes), || {
                    let read = compiler::span(compiler::BuildStage::Read, 0, 1);
                    let candidate = fetch_tile_candidate(
                        &client,
                        base_url,
                        key,
                        tile_bounds,
                        &resolution_label,
                        batch_tracker.as_deref(),
                        TileFetchPolicy {
                            bypass_cache: attempt == 2,
                            mirrors: plan.asset_mirrors.as_deref(),
                            cancel: Some(cancel),
                            require_cache: false,
                        },
                    )?;
                    drop(read);
                    cached = candidate.cached;
                    candidate_identity = Some(candidate.identity);
                    check()?;
                    stage = FailureStage::Reader;
                    let native_available =
                        memory::available().saturating_sub(candidate.bytes.capacity() as u64);
                    let mut reader = memory::with_available(native_available, || {
                        native::reader_cancellable(std::io::Cursor::new(candidate.bytes), cancel)
                    })?;
                    stage = FailureStage::Decode;
                    let points = decode_point_chunks_scaled(
                        &mut reader,
                        DecodeArea {
                            frame,
                            crs,
                            rings,
                            crops,
                        },
                        plan.vertical_scale_m,
                        cancel,
                        |chunk| journal.ingest(pairs, chunk, cancel),
                    )?;
                    check()?;
                    Ok(points)
                });
            journal.finish(pairs, result.is_ok());
            check()?;
            match result {
                Ok(points) => {
                    report.decoded_nodes += 1;
                    report.empty_nodes += u64::from(points == 0);
                    report.accepted_points = report.accepted_points.saturating_add(points);
                    report.recovered_nodes += u64::from(cached_corruption);
                    break;
                }
                Err(error) if fatal(&error) => {
                    return Err(if cached_corruption {
                        SurfaceError::new(
                            error.code,
                            format!(
                                "replacement of corrupt cached node {key} refused: {}",
                                error.detail
                            ),
                        )
                    } else {
                        error
                    });
                }
                Err(error) => {
                    if stage != FailureStage::Fetch {
                        if let Some(identity) = candidate_identity {
                            super::super::cache::invalidate_tile(base_url, key, identity);
                        }
                        if cached && attempt == 1 {
                            report.cache_corruptions += 1;
                            cached_corruption = true;
                            continue;
                        }
                    }
                    report.failed_nodes.push(FailedNode {
                        key: key.clone(),
                        bounds: [bounds.0, bounds.1, bounds.2, bounds.3],
                        stage,
                        error,
                        cached_candidate: cached || cached_corruption,
                        attempts: attempt,
                    });
                    for pair in pairs.iter_mut() {
                        pair.mark_failed_region(bounds, cancel)?;
                    }
                    break;
                }
            }
        }
    }
    drop(journal);
    check()?;
    Ok(report)
}
