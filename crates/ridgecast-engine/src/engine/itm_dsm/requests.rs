//! Geometry and identity of prepared-surface requests.

use super::ALGORITHM_VERSION;
use super::coverage_geometry::ring_to_wgs84;
use crate::engine::lidar::{PairRequest, Terminal, cache, geometry};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SurfaceRequestKind {
    Link,
    Blob,
}
/// A node as the surface layer needs to see it.
///
/// The display name travels with the identity so that every log line, status
/// message, and download the surface layer produces can name the node the way
/// the user named it. IDs and coordinates stay for cache identity, which is the
/// only thing they are good for.
#[derive(Clone, Debug)]
pub struct Site {
    pub id: crate::graph::models::NodeId,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

impl Site {
    /// A resolved profile already carries the node's active name, so this never
    /// has to fall back to the ID.
    pub fn new(node: &crate::graph::models::ResolvedNodeProfile) -> Self {
        Self {
            id: node.id,
            name: node.name.clone(),
            lat: node.lat,
            lon: node.lon,
        }
    }
}
/// Builds a whole-corridor request. The terminals are put in a canonical order (southernmost,
/// then westernmost, first) so `a -> b` and `b -> a` share one cache key; heights are zero because the surface is
/// independent of antenna height and frequency.
pub(super) fn request(
    label: String,
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    request_over_spans(
        label,
        a,
        b,
        half_width_m,
        clutter_footprints,
        settings,
        vec![(0.0, 1.0)],
    )
}

/// [`request`] for a corridor only part of whose ground is wanted.
///
/// `corridor_spans` are fractions along `a` → `b` *as given*. They are flipped
/// with the terminals when those are reordered, so a caller measures them
/// against its own pair and never has to know about the canonical ordering.
fn request_over_spans(
    label: String,
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
    corridor_spans: Vec<(f64, f64)>,
) -> PairRequest {
    let flipped =
        a.1.total_cmp(&b.1)
            .then_with(|| a.2.total_cmp(&b.2))
            .is_gt();
    let (a, b) = if flipped { (b, a) } else { (a, b) };
    let corridor_spans = if flipped {
        reversed_spans(&corridor_spans)
    } else {
        corridor_spans
    };
    let distance_m = crate::engine::terrain::haversine_distance_m(a.1, a.2, b.1, b.2);
    PairRequest {
        label,
        corridor_spans,
        a: Terminal {
            node_id: a.0,
            name: String::new(),
            lat: a.1,
            lon: a.2,
            height_agl_m: 0.0,
        },
        b: Terminal {
            node_id: b.0,
            name: String::new(),
            lat: b.1,
            lon: b.2,
            height_agl_m: 0.0,
        },
        // Frequency does not affect a DSM/DTM extraction.
        distance_m,
        dsm_source: settings.dsm_source,
        catalog_source_id: settings.catalog_source_id.clone(),
        catalog_revision: crate::engine::lidar::sources::snapshot()
            .catalog
            .request_configuration_id(settings.dsm_source, settings.catalog_source_id.as_deref()),
        corridor_half_width_m: half_width_m,
        // Context belongs to node blobs only. Keeping link corridors at their
        // configured width prevents the node setting from increasing link I/O.
        surface_context_m: if !clutter_footprints.is_empty() {
            settings.surface_context_m
        } else {
            0.0
        },
        dsm_resolution_m: settings.dsm_resolution_m,
        surface_footprints_only: !clutter_footprints.is_empty(),
        clutter_footprints,
    }
}

/// Guards against NaN, non-positive or absurd (over 10,000 km) sizes before they reach geometry
/// or catalog code; `surface_context_m` may be zero.
pub(super) fn valid_extraction_settings(
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> bool {
    [
        settings.dsm_resolution_m,
        settings.link_half_width_m,
        settings.blob_max_range_m,
    ]
    .iter()
    .all(|v| v.is_finite() && *v > 0.0 && *v <= 10_000_000.0)
        && settings.surface_context_m.is_finite()
        && (0.0..=10_000_000.0).contains(&settings.surface_context_m)
}

/// A request with no display label, for tests. Nothing under test reads the
/// label — it only names a request to a user — so this spares every test call
/// site from inventing one.
#[cfg(test)]
pub(super) fn unlabeled_request(
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    request(
        String::new(),
        a,
        b,
        half_width_m,
        clutter_footprints,
        settings,
    )
}

/// One node's blob request, given the footprints already polygonized for it.
pub(super) fn blob_request_for(
    site: &Site,
    footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    // A one-meter center line gives the existing catalog/crop machinery a
    // non-degenerate pair; the connected footprint is the actual query area.
    let (lat, lon) = (site.lat, site.lon);
    let east_m = 1.0 / (111_320.0 * lat.to_radians().cos().abs().max(0.01));
    request(
        format!("clutter around {}", site.name),
        (format!("blob:{lat:.7}:{lon:.7}"), lat, lon),
        (
            format!("blob-edge:{lat:.7}:{lon:.7}"),
            lat,
            geometry::normalize_lon(lon + east_m),
        ),
        1.0,
        footprints,
        settings,
    )
}

/// One node's blob request, or `None` when blobs are off or unavailable here.
///
/// Shares its construction with [`prepare_node_blob`](super::prepare_node_blob) so a plan describes the
/// same ground the run will ask for. A planner that guessed differently would
/// be worse than none.
pub(super) fn blob_request(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<PairRequest> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    land_cover.fetch_tile_for_point(site.lat, site.lon)?;
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    Some(blob_request_for(site, footprints, &settings.itm_dsm))
}

/// Mirrors spans (fractions along a path) for the opposite travel direction, keeping them sorted.
pub(super) fn reversed_spans(spans: &[(f64, f64)]) -> Vec<(f64, f64)> {
    spans
        .iter()
        .rev()
        .map(|&(from, to)| (1.0 - to, 1.0 - from))
        .collect()
}

/// Compatibility request for a whole corridor. Calculation consumers instead
/// retain a `SurfacePlan`, including its selected spans and settings.
pub(super) fn link_request(a: &Site, b: &Site) -> Option<PairRequest> {
    link_request_for(
        a,
        b,
        vec![(0.0, 1.0)],
        &crate::engine::propagation::settings(),
    )
}

/// Corridor request for `spans` of a link, or `None` when the coordinates or extraction settings
/// are invalid, the model is not ITM, link corridors are off, or `spans` is empty.
pub(super) fn link_request_for(
    a: &Site,
    b: &Site,
    spans: Vec<(f64, f64)>,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<PairRequest> {
    if !geometry::valid_coordinate(a.lat, a.lon)
        || !geometry::valid_coordinate(b.lat, b.lon)
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.link_corridors
        || spans.is_empty()
    {
        return None;
    }
    Some(request_over_spans(
        format!("link corridor {} <-> {}", a.name, b.name),
        (a.id.to_string(), a.lat, a.lon),
        (b.id.to_string(), b.lat, b.lon),
        settings.itm_dsm.link_half_width_m,
        Vec::new(),
        &settings.itm_dsm,
        spans,
    ))
}
/// How much further out a cache miss reaches than it was asked to.
///
/// Nodes in a network sit close together, so their crops overlap heavily. When
/// one has to be built anyway, widening it means the *next* node's request is
/// usually contained by it and `covering_surface` answers without touching the
/// network at all. The extra ground is close to free: whatever the wider crop
/// shares with an earlier one is already in the point-cloud store, so only
/// genuinely new tiles are fetched.
pub(super) const MISS_CONTEXT_EXPANSION: f64 = 2.0;

/// Ceiling on the widened margin, in meters.
///
/// Area grows with the square of the margin, so this stops a generous configured
/// context from turning one miss into a download of the whole county.
pub(super) const MAX_EXPANDED_CONTEXT_M: f64 = 1_000.0;

/// The crop actually built when a request misses the cache.
///
/// Only the contextual margin grows. The corridor or footprint the answer
/// depends on is untouched, so the surface still means exactly what the request
/// asked for — it simply covers more ground around it.
pub(super) fn expanded_for_miss(request: &PairRequest) -> PairRequest {
    let mut expanded = request.clone();
    if !request.clutter_footprints.is_empty() {
        expanded.surface_context_m =
            (request.surface_context_m * MISS_CONTEXT_EXPANSION).min(MAX_EXPANDED_CONTEXT_M);
    }
    expanded
}

/// Cache key for a request, derived from the ground it prepares rather than
/// from the request that asked for it.
///
/// Two requests that cut the same rectangle share an entry — which is the
/// common case, because every node inside one land-cover component outlines the
/// same component and every coverage setting change re-asks for it.
pub(super) fn surface_key_for(request: &PairRequest) -> String {
    if request.validate().is_err() {
        return "invalid-surface-request".into();
    }
    let frame = geometry::LocalFrame::for_pair(request);
    // Geographic, so two requests that prepare the same rectangle from
    // different frames resolve to one entry.
    let rings: Vec<Vec<(f64, f64)>> = geometry::surface_rings(request, &frame)
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    format!(
        "itm-v{ALGORITHM_VERSION}-{}",
        cache::surface_key(&rings, request)
    )
}
