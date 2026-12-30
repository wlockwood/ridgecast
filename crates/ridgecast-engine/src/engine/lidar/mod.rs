//! LiDAR-derived surfaces: catalog resolution, point-cloud extraction, the
//! local-frame geometry the crops are cut in, and the on-disk surface cache.
//!
//! Everything here exists to turn public LiDAR into the DSM/DTM pair that
//! [`crate::engine::itm_dsm`] composes into a clutter profile.

mod binary;
pub mod cache;
pub mod catalog;
pub(crate) mod control;
pub mod geometry;
pub mod mirrors;
pub mod net;
pub mod plan;
pub mod remote;
pub mod report;
pub mod sources;
pub mod surface;

use crate::engine::propagation::DsmSource;
use serde::{Deserialize, Serialize};

/// Version of the DSM/DTM/mesh construction algorithm. Bumping it invalidates
/// every cached surface and scene, so change it whenever geometry changes.
// Version 2 refreshed catalog selections made before dateline-safe crop/probe geometry.
// Version 3 discards surfaces built before ground registration was corrected.
pub const GEOMETRY_ALGORITHM_VERSION: u32 = 3;

/// Version of the NLCD class -> radio material table. Same rule as above.
pub const MATERIAL_MAP_VERSION: u32 = 1;

/// Longest human-readable error detail retained anywhere. Adapter stderr and
/// PDAL output can be enormous; a report is not a log file.
const MAX_DETAIL_CHARS: usize = 400;

/// Stored sanitized details may include one truncation marker after the limit.
fn bounded_detail(detail: &str) -> bool {
    let length = detail.chars().count();
    length <= MAX_DETAIL_CHARS || (length == MAX_DETAIL_CHARS + 1 && detail.ends_with('…'))
}

/// Structured failure codes. Callers branch on the code; the detail string is
/// for humans only and must never be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceErrorCode {
    CatalogUnavailable,
    /// Work Offline is set, so no LiDAR could be fetched. Not a data problem:
    /// callers keep their categorical clutter and carry on.
    DownloadsOffline,
    NoAcquisitionCoverage,
    /// An endpoint reported that a requested remote object does not exist.
    AssetMissing,
    PdalFailed,
    /// Timeout, connection failure, throttling or transient server failure.
    ProviderUnavailable,
    SurfaceIncomplete,
    SurfaceTooLarge,
    CacheSerializationFailed,
    Canceled,
}

impl SurfaceErrorCode {
    /// Stable variant name used in `Display` output and machine-readable reports.
    pub const fn key(self) -> &'static str {
        match self {
            Self::CatalogUnavailable => "CatalogUnavailable",
            Self::DownloadsOffline => "DownloadsOffline",
            Self::NoAcquisitionCoverage => "NoAcquisitionCoverage",
            Self::AssetMissing => "AssetMissing",
            Self::PdalFailed => "PdalFailed",
            Self::ProviderUnavailable => "ProviderUnavailable",
            Self::SurfaceIncomplete => "SurfaceIncomplete",
            Self::SurfaceTooLarge => "SurfaceTooLarge",
            Self::CacheSerializationFailed => "CacheSerializationFailed",
            Self::Canceled => "Canceled",
        }
    }

    /// Short user-facing phrase for the badge beside loss/SNR.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::CatalogUnavailable => "LiDAR catalog unavailable",
            Self::DownloadsOffline => "downloads are offline",
            Self::NoAcquisitionCoverage => "no LiDAR coverage",
            Self::AssetMissing => "LiDAR source object missing",
            Self::PdalFailed => "LiDAR extraction failed",
            Self::ProviderUnavailable => "LiDAR provider temporarily unavailable",
            Self::SurfaceIncomplete => "incomplete surface data",
            Self::SurfaceTooLarge => "surface too large",
            Self::CacheSerializationFailed => "cache serialization failed",
            Self::Canceled => "canceled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceError {
    pub code: SurfaceErrorCode,
    /// Bounded, sanitized detail. Never contains temporary paths, environment
    /// dumps, or URL credentials.
    pub detail: String,
}

impl SurfaceError {
    /// Builds an error whose detail is run through `sanitize_detail` (paths and query strings
    /// removed, length bounded).
    pub fn new(code: SurfaceErrorCode, detail: impl AsRef<str>) -> Self {
        Self {
            code,
            detail: sanitize_detail(detail.as_ref()),
        }
    }

    pub fn canceled() -> Self {
        Self {
            code: SurfaceErrorCode::Canceled,
            detail: String::new(),
        }
    }

    /// Human-readable text: the code's summary, followed by the detail when there is one.
    pub fn reason(&self) -> String {
        if self.detail.is_empty() {
            self.code.summary().to_string()
        } else {
            format!("{}: {}", self.code.summary(), self.detail)
        }
    }
}

impl std::fmt::Display for SurfaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "[{}] {}", self.code.key(), self.reason())
    }
}

impl std::error::Error for SurfaceError {}

/// Strips information that must not reach a report, a log, or an exported file,
/// then bounds the length.
///
/// Temporary directories embed the OS user name; catalog URLs can carry signed
/// query strings. Neither belongs in a shareable batch report.
fn sanitize_detail(detail: &str) -> String {
    let temp_root = std::env::temp_dir();
    let temp_root = temp_root.to_string_lossy();
    let mut cleaned = String::with_capacity(detail.len().min(MAX_DETAIL_CHARS + 8));
    for token in detail.split_whitespace() {
        let token = if !temp_root.is_empty() && token.contains(temp_root.as_ref()) {
            "<temp>"
        } else if let Some((base, _query)) = token.split_once('?') {
            // Keep the endpoint, drop anything that could be a credential.
            if base.starts_with("http") {
                base
            } else {
                token
            }
        } else {
            token
        };
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(token);
        if cleaned.chars().count() >= MAX_DETAIL_CHARS {
            break;
        }
    }
    if cleaned.chars().count() > MAX_DETAIL_CHARS {
        cleaned = cleaned.chars().take(MAX_DETAIL_CHARS).collect::<String>() + "…";
    }
    cleaned
}

pub type SurfaceResult<T> = Result<T, SurfaceError>;

/// One end of a link, in physical units.
///
/// `height_agl_m` is the *physical* antenna height above local ground. It is
/// never the legacy ITM clutter-effective height: the mesh already contains
/// clutter, so subtracting it again would double-count.
#[derive(Clone, Debug, PartialEq)]
pub struct Terminal {
    pub node_id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub height_agl_m: f64,
}

/// One unordered physical propagation job.
///
/// Passive propagation is reciprocal, so `A -> B` and `B -> A` are one job.
#[derive(Clone, Debug)]
pub struct PairRequest {
    /// How to name this request to a user: node names, not IDs or coordinates.
    /// Diagnostics and logs quote this; nothing cached or hashed reads it, so
    /// renaming a node never invalidates its ground.
    pub label: String,
    /// Fractions of the corridor, measured from `a` to `b`, whose ground is
    /// actually wanted. `[(0.0, 1.0)]` is the whole corridor.
    ///
    /// A path spends most of a long link far above anything a measured surface
    /// can represent, and buying point clouds for that ground is the single
    /// largest avoidable download a run makes. Whoever knows the path's
    /// clearance narrows this; see
    /// [`crate::engine::itm_dsm::obstructable_corridor_spans`].
    pub corridor_spans: Vec<(f64, f64)>,
    /// Ordered so that `a` is the lower node ID. Reciprocity makes the choice
    /// arbitrary; determinism makes the cache key stable.
    pub a: Terminal,
    pub b: Terminal,
    pub distance_m: f64,
    pub dsm_source: DsmSource,
    /// Frozen source selection, independent of the legacy provider alias.
    pub catalog_source_id: Option<String>,
    pub catalog_revision: Option<[u8; 32]>,
    pub corridor_half_width_m: f64,
    /// Extra surface area around a requested node-footprint envelope. Link
    /// corridors do not use this value.
    pub surface_context_m: f64,
    pub dsm_resolution_m: f64,
    /// Uses `clutter_footprints` as the complete prepared area instead of
    /// adding the synthetic terminal-to-terminal corridor first.
    pub surface_footprints_only: bool,
    /// Closed WGS84 rings for the connected NLCD footprints around each
    /// terminal, so the fetched scene ends on a natural land-cover boundary
    /// rather than on an artificial vertical wall at the corridor edge.
    pub clutter_footprints: Vec<Vec<(f64, f64)>>,
}

impl PairRequest {
    pub(crate) fn source_key(&self) -> std::borrow::Cow<'_, str> {
        self.catalog_source_id.as_deref().map_or_else(
            || {
                self.catalog_revision.map_or_else(
                    || std::borrow::Cow::Borrowed(self.dsm_source.key()),
                    |revision| {
                        std::borrow::Cow::Owned(format!("{}:{revision:?}", self.dsm_source.key()))
                    },
                )
            },
            |id| std::borrow::Cow::Owned(format!("catalog:{id}:{:?}", self.catalog_revision)),
        )
    }

    /// Validate authored input before keys, angle wrapping, projection or crop allocation.
    /// Every limit here (10,000 km, 4096 spans/rings, 1M ring points) caps work a hostile or
    /// corrupt request could otherwise demand.
    pub fn validate(&self) -> SurfaceResult<()> {
        let valid = self.catalog_source_id.as_ref().is_none_or(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) && geometry::valid_coordinate(self.a.lat, self.a.lon)
            && geometry::valid_coordinate(self.b.lat, self.b.lon)
            && self.distance_m.is_finite()
            && (0.0..=10_000_000.0).contains(&self.distance_m)
            && self.corridor_half_width_m.is_finite()
            && self.corridor_half_width_m > 0.0
            && self.corridor_half_width_m <= 10_000_000.0
            && self.surface_context_m.is_finite()
            && (0.0..=10_000_000.0).contains(&self.surface_context_m)
            && self.dsm_resolution_m.is_finite()
            && self.dsm_resolution_m > 0.0
            && self.dsm_resolution_m <= 10_000_000.0
            && self.corridor_spans.len() <= 4096
            && self
                .corridor_spans
                .iter()
                .all(|&(a, b)| a.is_finite() && b.is_finite() && 0.0 <= a && a <= b && b <= 1.0)
            && self.clutter_footprints.len() <= 4096
            && self.clutter_footprints.iter().all(|ring| {
                ring.len() >= 4
                    && ring.len() <= 1_000_000
                    && ring
                        .iter()
                        .all(|&(lon, lat)| geometry::valid_coordinate(lat, lon))
            });
        if !valid {
            return Err(geometry::invalid_geometry(
                "invalid LiDAR request coordinates, spacing or geometry",
            ));
        }
        // Limit the scene to a supported hemisphere before the local projection
        // can encounter an antipode. All arguments above are already finite.
        // Footprints are measured from `a` (5,000 km), so they stay within one hemisphere of it.
        if crate::engine::terrain::haversine_distance_m(
            self.a.lat, self.a.lon, self.b.lat, self.b.lon,
        ) > 10_000_000.0
            || self.clutter_footprints.iter().flatten().any(|&(lon, lat)| {
                crate::engine::terrain::haversine_distance_m(self.a.lat, self.a.lon, lat, lon)
                    > 5_000_000.0
            })
        {
            return Err(geometry::invalid_geometry(
                "LiDAR request exceeds the supported local scene",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal to go to the network must abort the surface. Building one from
    /// whatever tiles arrived leaves a hole, and a hole in a DSM reads as free
    /// space — an obstructed link would look excellent.
    #[test]
    fn declining_to_download_is_distinguishable_from_missing_data() {
        assert!(net::is_refusal(SurfaceErrorCode::Canceled));
        assert!(net::is_refusal(SurfaceErrorCode::DownloadsOffline));
        assert!(!net::is_refusal(SurfaceErrorCode::NoAcquisitionCoverage));
        assert!(!net::is_refusal(SurfaceErrorCode::PdalFailed));
    }

    #[test]
    fn error_detail_drops_temporary_paths_and_query_strings() {
        let temp = std::env::temp_dir()
            .join("ridgecast_secret_user")
            .display()
            .to_string();
        let error = SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("failed reading {temp} from https://example.com/ept.json?X-Amz-Signature=abc"),
        );
        assert!(!error.detail.contains("ridgecast_secret_user"));
        assert!(!error.detail.contains("X-Amz-Signature"));
        assert!(error.detail.contains("https://example.com/ept.json"));
    }

    #[test]
    fn error_detail_is_bounded() {
        let error = SurfaceError::new(SurfaceErrorCode::PdalFailed, "x ".repeat(10_000));
        assert!(error.detail.chars().count() <= MAX_DETAIL_CHARS + 1);
    }
}
