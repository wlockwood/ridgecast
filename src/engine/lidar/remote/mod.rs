//! Executable provider discovery and immutable remote acquisition descriptions.
use super::{SurfaceResult, geometry};
use crate::engine::terrain::RasterBounds;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) const PIPELINE_VERSION: u32 = 1;

pub(crate) mod crs;
pub(crate) mod discovery;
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
    #[serde(default)]
    pub bbox: Option<[f64; 4]>,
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
            bbox: None,
            mirrors: None,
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
}
impl ReadContext {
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
