//! Native Rust LiDAR point cloud reader and DSM/DTM surface rasterizer.
//!
//! Replaces the external PDAL runtime (`pdal.exe`) with a pure-Rust pipeline
//! using `las` / `laz` for decompression, `rayon` for parallel tile fetching,
//! and `tiff` for GeoTIFF raster output.
//!
//! # Coordinate reference systems
//!
//! Public LiDAR is never delivered in the local frame RidgeCast rasterizes
//! into. USGS 3DEP EPT is EPSG:3857; NOAA coastal surveys are commonly UTM.
//! Every point is therefore reprojected source CRS -> WGS84 -> [`LocalFrame`]
//! before binning. An unrecognized CRS is a hard error: silently treating
//! projected meters as degrees puts the whole acquisition outside the crop and
//! yields an empty raster indistinguishable from "this area has no LiDAR".

use super::{
    SurfaceError, SurfaceErrorCode, SurfaceResult, geometry,
    geometry::{LocalFrame, NODATA},
};

pub mod compiler;
pub(crate) mod encoding;
pub(crate) mod memory;
mod native;
pub(crate) mod remote_points;
pub mod runtime;

/// Which surface a pipeline produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// Maximum first/surface returns: buildings and canopy tops.
    Dsm,
    /// Classified ground returns.
    Dtm,
}

use las::Reader;
use rayon::prelude::*;
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
thread_local! {
    static DECODED_POINT_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_WORKING_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static TEST_CHUNK_POINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(memory::CHUNK_POINTS) };
}

/// One crop-aligned pair per requested crop, with the node tallies from building them.
pub struct SurfaceBuild {
    pub pairs: Vec<SurfacePair>,
    pub report: super::report::SurfaceBuildReport,
}

mod ept;
mod geotiff;
mod points;
mod raster;
mod synthesis;

pub use ept::{
    EptHeader, EptSrs, NodeBudgetFallback, PlannedTile, PlannedTiles, SourceDetail, base_url_of,
    build_surfaces_from_ept_url, build_surfaces_from_ept_url_for_generation,
    build_surfaces_from_plan, extract_surfaces_from_ept_url, plan_tiles, warm_tiles,
};
use ept::{
    MAX_EPT_DOCUMENT_BYTES, MAX_NODES, TileFetchPolicy, fetch_tile_candidate, geographic_bounds,
    ingest_surfaces_from_plan, plan_tiles_with_mirrors, read_dataset_document, union_of,
};
pub(crate) use ept::{TileFetchProgress, warm_planned_tiles_progress};
pub use geotiff::{write_density_geotiff, write_geotiff, write_obstruction_geotiff};
use points::{DecodeArea, DecodedPoint, decode_point_chunks_scaled};
pub use points::{SourceCrs, build_surfaces_from_laz, extract_surfaces_from_laz};
#[cfg(test)]
use points::{decode_point_chunks, decode_points};
pub use raster::SurfaceRaster;
pub(super) use raster::try_filled_vec;
use raster::{raster_dimensions, try_clone_slice};
pub use synthesis::SurfacePair;
use synthesis::{MAX_DTM_GAP_SPAN_M, ingest_into_tiles, surface_pairs_for_crops};

/// Downloads-window label for a LiDAR fetch, tagged with the link corridor or proximity blob
/// that asked for it when the tracker's trigger or request context says so.
pub(crate) fn lidar_download_type(suffix: Option<&str>) -> String {
    let kind = match crate::engine::download_tracker::current_trigger() {
        crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor => {
            Some("link corridor")
        }
        crate::engine::download_tracker::DownloadTrigger::LidarProximityBlob => {
            Some("proximity blob")
        }
        _ => match crate::engine::download_tracker::current_request_context() {
            Some(crate::engine::download_tracker::DownloadContext::LinkCorridor { .. }) => {
                Some("link corridor")
            }
            Some(crate::engine::download_tracker::DownloadContext::ProximityBlob { .. }) => {
                Some("proximity blob")
            }
            _ => None,
        },
    };
    match (kind, suffix) {
        (Some(k), Some(s)) => format!("LiDAR point cloud ({k} {s})"),
        (Some(k), None) => format!("LiDAR point cloud ({k})"),
        (None, Some(s)) => format!("LiDAR point cloud ({s})"),
        (None, None) => "LiDAR point cloud".to_string(),
    }
}

#[cfg(test)]
mod prefetch_progress_tests;
#[cfg(test)]
mod tests;
