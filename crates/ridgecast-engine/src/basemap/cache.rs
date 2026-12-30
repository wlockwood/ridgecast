use super::{BaseMap, MAX_TILE_BODY_BYTES, decode_image_with_limit};
use crate::engine::source_health::{Outcome, Source, http_outcome};
use crate::engine::{disk_cache, download_tracker as tracker, terrain::RasterBounds};
use crate::export_job::ExportControl;
use crate::offline_task::{DataReadiness, Status, tile_row};
use crate::slippy::TileId;
use http_cache::{CACacheManager, CacheManager, HttpResponse};
use std::{io::Read, path::Path, time::Duration};

const VERIFY_LIMIT: usize = 512;
// OpenTopoMap asks clients to avoid heavy downloads. Bound the entire explicit
// request, keep it serial and reuse every decodable cached tile.
const PREPARE_LIMIT: usize = 16;

pub fn normal_tile(body: &[u8]) -> Option<image::RgbaImage> {
    decode_image_with_limit(body, 256).filter(|image| image.dimensions() == (256, 256))
}

impl BaseMap {
    pub fn cache_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Road => Some("road"),
            Self::Topographic => Some("topographic"),
            Self::Satellite => Some("satellite"),
        }
    }

    pub fn url(self, tile: TileId) -> String {
        self.tile_url(tile.zoom.into(), tile.x.into(), tile.y.into())
    }
}

/// Used only on workers. No HTTP client is involved in restoring a tile.
pub struct TileCache {
    manager: CACacheManager,
    runtime: tokio::runtime::Runtime,
    source: BaseMap,
}
impl TileCache {
    pub fn new(root: &Path, source: BaseMap) -> Option<Self> {
        Some(Self {
            manager: CACacheManager::new(root.join(source.cache_name()?), false),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?,
            source,
        })
    }

    pub fn image(&self, tile: TileId) -> Option<image::RgbaImage> {
        let url = self.source.url(tile);
        let key = format!("GET:{url}");
        let entry = cacache::metadata_sync(&self.manager.path, &key).ok()??;
        // Bound the serialized response (body plus headers/policy) before loading it.
        if entry.size > MAX_TILE_BODY_BYTES as usize + 128 * 1024 {
            return None;
        }
        let (response, _) = self.runtime.block_on(self.manager.get(&key)).ok()??;
        if response.status != 200 {
            return None;
        }
        normal_tile(&response.body)
    }

    fn prepare_tile(
        &self,
        client: &reqwest::blocking::Client,
        tile: TileId,
        checkpoint: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let url = self.source.url(tile);
        checkpoint()?;
        let attempt = Source::new("Basemap tiles", &url)
            .with_bounds(crate::slippy::tile_bounds(tile))
            .admit()
            .map_err(|delay| {
                format!("Basemap source is temporarily deferred. Retry in {delay:.0?}.")
            })?;
        let mut res = match client.get(&url).send() {
            Ok(response) => response,
            Err(error) => {
                attempt.finish(Outcome::Transport);
                return Err(error.without_url().to_string());
            }
        };
        if !res.status().is_success() {
            attempt.finish(http_outcome(res.status(), res.headers()));
            return Err(format!("Basemap source returned HTTP {}.", res.status()));
        }
        if res.status().as_u16() != 200
            || res
                .content_length()
                .is_some_and(|len| len > MAX_TILE_BODY_BYTES)
        {
            attempt.finish(Outcome::InvalidData);
            return Err("Unexpected basemap tile response.".into());
        }
        let mut body = Vec::new();
        let mut buf = [0; 16 * 1024];
        loop {
            checkpoint()?;
            let n = match res.read(&mut buf) {
                Ok(n) => n,
                Err(error) => {
                    attempt.finish(Outcome::Transport);
                    return Err(error.to_string());
                }
            };
            if n == 0 {
                break;
            }
            if body.len() + n > MAX_TILE_BODY_BYTES as usize {
                attempt.finish(Outcome::InvalidData);
                return Err("Oversized tile.".into());
            }
            body.extend_from_slice(&buf[..n]);
        }
        if normal_tile(&body).is_none() {
            attempt.finish(Outcome::InvalidData);
            return Err("Invalid basemap image.".into());
        }
        attempt.finish(Outcome::Success);
        let response = HttpResponse {
            body,
            headers: res.headers().into(),
            status: res.status().as_u16(),
            url: res.url().clone(),
            version: res
                .version()
                .try_into()
                .map_err(|_| "Unknown HTTP version")?,
            metadata: None,
        };
        checkpoint()?;
        self.store(&url, response)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn store_fixture(&self, url: &str, response: HttpResponse) -> Result<(), String> {
        self.store(url, response)
    }

    fn store(&self, url: &str, response: HttpResponse) -> Result<(), String> {
        let req = http::Request::get(url)
            .header("User-Agent", "ridgecast/0.1 (desktop map client)")
            .body(())
            .map_err(|e| e.to_string())?;
        let policy = http_cache_semantics::CachePolicy::new(
            &req,
            &response.parts().map_err(|e| e.to_string())?,
        );
        if !policy.is_storable() {
            return Err("The provider disallows caching this response.".into());
        }
        let bytes = response.body.len();
        self.runtime
            .block_on(self.manager.put(format!("GET:{url}"), response, policy))
            .map_err(|e| e.to_string())?;
        disk_cache::note_bytes_written(bytes);
        Ok(())
    }
}

pub fn tiles(bounds: RasterBounds, zooms: [u8; 2]) -> Option<Vec<TileId>> {
    let mut result = Vec::new();
    for zoom in zooms[0]..=zooms[1] {
        let (west, north) = crate::slippy::lat_lon_to_tile(bounds.west, bounds.north, zoom);
        let (east, south) = crate::slippy::lat_lon_to_tile(bounds.east, bounds.south, zoom);
        let count = u64::from(east - west + 1) * u64::from(south - north + 1);
        if count > (VERIFY_LIMIT - result.len()) as u64 {
            return None;
        }
        for y in north..=south {
            for x in west..=east {
                result.push(TileId { x, y, zoom });
            }
        }
    }
    Some(result)
}

pub fn inspect(
    root: &Path,
    source: BaseMap,
    zooms: [u8; 2],
    bounds: RasterBounds,
    prepare: bool,
    control: &ExportControl,
) -> Result<DataReadiness, String> {
    control.check()?;
    let prefix = format!("{} zooms {}–{}.", source.label(), zooms[0], zooms[1]);
    let special =
        |status, note: &str| tile_row("basemap", 0, 0, Some(status), format!("{prefix} {note}"));
    if source == BaseMap::None {
        return Ok(special(
            Status::Unsupported,
            "The selected background uses no image tiles.",
        ));
    }
    if zooms[1] > source.max_zoom() || bounds.south < -85.05112878 || bounds.north > 85.05112878 {
        return Ok(special(
            Status::Unsupported,
            "The requested zooms or latitude exceed this tile source's coverage.",
        ));
    }
    let Some(tiles) = tiles(bounds, zooms) else {
        return Ok(special(
            Status::Capped,
            "More than 512 tiles. Narrow the area or zoom range.",
        ));
    };
    let cache = TileCache::new(root, source).ok_or("Could not open basemap cache worker")?;
    let allow_fetch = source == BaseMap::Topographic && tiles.len() <= PREPARE_LIMIT;
    let client = (prepare && allow_fetch)
        .then(|| {
            reqwest::blocking::Client::builder()
                .user_agent("ridgecast/0.1 (desktop map client)")
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    let generation = tracker::current_download_generation();
    let revision = disk_cache::clear_revision(disk_cache::CacheCategory::MapTiles);
    let mut valid = 0;
    let mut preparation_issue = None;
    for tile in &tiles {
        control.check()?;
        if revision != disk_cache::clear_revision(disk_cache::CacheCategory::MapTiles) {
            return Err("The map cache changed. Check again.".into());
        }
        if cache.image(*tile).is_some() {
            valid += 1;
            continue;
        }
        if let Some(client) = &client {
            let ticket = tracker::begin_download_for_generation(generation)
                .ok_or("Basemap preparation interrupted.")?;
            let checkpoint = || {
                control.check()?;
                if tracker::control_state() != tracker::DownloadControlState::Running
                    || !tracker::checkpoint_cancellable(ticket, &|| control.canceled())
                    || revision != disk_cache::clear_revision(disk_cache::CacheCategory::MapTiles)
                {
                    return Err("Basemap preparation interrupted.".to_owned());
                }
                Ok(())
            };
            let id = format!("task-basemap-{}-{}-{}", tile.zoom, tile.x, tile.y);
            tracker::register_download(
                id.clone(),
                "Topographic basemap".into(),
                bounds,
                format!("zoom {}", tile.zoom),
                None,
                Some(source.url(*tile)),
            );
            let result = cache.prepare_tile(client, *tile, checkpoint);
            tracker::unregister_download(&id);
            match result {
                Ok(()) => valid += 1,
                Err(error) => {
                    preparation_issue.get_or_insert(error);
                }
            }
            checkpoint()?;
        }
    }
    let note = match source {
        BaseMap::Road => {
            "OpenStreetMap permits interactive cache reuse. Offline prefetch is disabled."
        }
        BaseMap::Satellite => {
            "This Esri imagery endpoint supports interactive cache reuse. Offline export requires a separate service."
        }
        _ if !allow_fetch => {
            "All listed tiles were checked. Narrow to 16 tiles or fewer to download missing Topographic tiles."
        }
        _ => "Preparation downloads missing Topographic tiles one at a time.",
    };
    let mut row = tile_row(
        "basemap",
        valid,
        tiles.len(),
        None,
        format!("{prefix} {note}"),
    );
    row.preparation_issue = preparation_issue;
    Ok(row)
}
