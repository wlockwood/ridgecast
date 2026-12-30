//! Executable provider discovery and immutable remote acquisition descriptions.
use super::{SurfaceResult, geometry};
use crate::engine::terrain::RasterBounds;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) const PIPELINE_VERSION: u32 = 1;

pub(crate) mod crs;
pub mod discovery;
pub(crate) mod io;
pub(crate) mod queue;
pub(crate) mod rasters;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AssetSpec {
    /// Unsigned canonical identity. Delivery signing stays inside remote I/O.
    pub url: String,
    #[serde(default)]
    pub epsg: Option<u32>,
    #[serde(default)]
    pub vertical_scale_m: Option<f64>,
    #[serde(default)]
    pub vertical_datum: Option<String>,
    #[serde(default)]
    pub token_url: Option<String>,
    /// A catalog explicitly states that this direct asset is public; do not
    /// infer a Planetary Computer SAS service from its Azure hostname.
    #[serde(default)]
    pub public_azure: bool,
    /// Classifies progress and retry tracking for shared numeric range reads.
    #[serde(default)]
    pub data_class: RemoteDataClass,
    /// Configured terrain/land-cover cache directory for this request. LiDAR
    /// keeps using its existing configured point-cloud store.
    #[serde(skip)]
    pub cache_root: Option<std::path::PathBuf>,
    #[serde(default)]
    pub bbox: Option<[f64; 4]>,
    /// The bbox is only an index envelope, not proof that every pixel in it
    /// has measured data. Preserve it for selection but not coverage claims.
    #[serde(default)]
    pub bbox_is_envelope: bool,
    /// Frozen same-object transport overrides. None uses the canonical endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
}
impl AssetSpec {
    pub(crate) fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            epsg: None,
            vertical_scale_m: None,
            vertical_datum: None,
            token_url: None,
            public_azure: false,
            data_class: RemoteDataClass::Lidar,
            cache_root: None,
            bbox: None,
            bbox_is_envelope: false,
            mirrors: None,
        }
    }

    pub(crate) fn with_data_class(mut self, class: RemoteDataClass) -> Self {
        self.data_class = class;
        self
    }

    pub(crate) fn with_cache_root(mut self, root: std::path::PathBuf) -> Self {
        self.cache_root = Some(root);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RemoteDataClass {
    #[default]
    Lidar,
    Terrain,
    LandCover,
}

impl RemoteDataClass {
    pub(crate) fn tracker_type(self) -> &'static str {
        match self {
            Self::Lidar => "LiDAR source",
            Self::Terrain => "GEDTM-30",
            Self::LandCover => "LandCover",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetKind {
    Ept,
    Copc,
    Las,
    CsvPair,
    RasterPair,
    HeightRaster,
    ArcGisPair,
    WcsPair,
    AlignedRasterPair,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RemoteAsset {
    pub id: String,
    pub acquisition_id: String,
    pub year: u16,
    pub kind: AssetKind,
    pub surface: AssetSpec,
    pub ground: Option<AssetSpec>,
    pub bbox: Option<[f64; 4]>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Discovery {
    pub assets: Vec<RemoteAsset>,
    pub complete: bool,
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct ReadContext {
    pub cancel: Arc<AtomicBool>,
    pub generation: u64,
    pub bounds: RasterBounds,
    /// Grid spacing in metres the caller is building, shown as the download's
    /// "Resolution". `None` when the read serves no particular grid (discovery,
    /// metadata, tests).
    pub resolution_m: Option<f64>,
}
impl ReadContext {
    /// Download-window text for the grid these reads serve.
    pub(crate) fn resolution_label(&self) -> String {
        match self.resolution_m.filter(|m| m.is_finite() && *m > 0.0) {
            Some(m) => format!("{} m grid", (m * 100.0).round() / 100.0),
            None => "source data".to_string(),
        }
    }

    pub(crate) fn check(&self) -> SurfaceResult<()> {
        use std::sync::atomic::Ordering;
        if self.cancel.load(Ordering::Acquire)
            || !crate::engine::download_tracker::current_task_active()
            || !crate::engine::download_tracker::is_cancel_generation_current(self.generation)
        {
            return Err(super::SurfaceError::canceled());
        }
        Ok(())
    }
}
impl super::control::TransferInterest for ReadContext {
    fn is_interested(&self) -> bool {
        self.check().is_ok()
    }
    fn download_generation(&self) -> u64 {
        self.generation
    }
}

/// Geographic envelope for discovery. Readers still use exact requested rings/crops.
pub(crate) fn area_bounds(area: &geometry::RequestGeometry) -> RasterBounds {
    geometry::geographic_bounds(&area.frame, area.rings.iter().flatten().copied())
}

impl Discovery {
    pub(crate) fn retained_bytes(&self) -> u64 {
        let spec = |s: &AssetSpec| {
            s.url.capacity()
                + s.vertical_datum.as_ref().map_or(0, String::capacity)
                + s.token_url.as_ref().map_or(0, String::capacity)
                + s.mirrors.as_ref().map_or(0, |mirrors| {
                    mirrors.capacity()
                        * std::mem::size_of::<crate::engine::geodata_sources::MirrorEndpoint>()
                        + mirrors
                            .iter()
                            .map(|m| m.label.capacity() + m.url_template.capacity())
                            .sum::<usize>()
                })
        };
        (self.assets.capacity() * std::mem::size_of::<RemoteAsset>()
            + self
                .assets
                .iter()
                .map(|asset| {
                    asset.id.capacity()
                        + asset.acquisition_id.capacity()
                        + spec(&asset.surface)
                        + asset.ground.as_ref().map_or(0, spec)
                })
                .sum::<usize>()
            + self.notes.capacity() * std::mem::size_of::<String>()
            + self.notes.iter().map(String::capacity).sum::<usize>()) as u64
    }
}

#[cfg(test)]
mod resolution_label_tests {
    use super::*;

    fn context(resolution_m: Option<f64>) -> ReadContext {
        ReadContext {
            resolution_m,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: 0,
            bounds: crate::engine::lidar::net::world_bounds(),
        }
    }

    #[test]
    fn download_resolution_names_the_requested_grid() {
        assert_eq!(context(Some(1.0)).resolution_label(), "1 m grid");
        assert_eq!(context(Some(0.5)).resolution_label(), "0.5 m grid");
        assert_eq!(context(Some(30.0)).resolution_label(), "30 m grid");
    }

    #[test]
    fn download_resolution_falls_back_without_a_usable_grid() {
        for value in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
            assert_eq!(context(value).resolution_label(), "source data");
        }
    }
}
