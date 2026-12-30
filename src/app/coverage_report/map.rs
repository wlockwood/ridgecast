//! Renders the radio locations captured by a coverage report.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::ImageEncoder as _;
use walkers::{Position, TileId, sources::Attribution};

use crate::analysis::jobs::CancellationToken;
use crate::app::coverage_export::{
    ViewportGeometry, composite_tiles, draw_marker_dot, lat_to_world_y, lon_to_world_x,
};
use crate::basemap::{
    BaseMap,
    cache::TileCache,
    interactive::{Load, RasterLoader},
};
use crate::engine::download_tracker::{self, DownloadControlState};
use crate::map::tiles::{MapManager, tile_key};

const TILE_SIZE: f64 = 256.0;
const MAP_MARGIN: f64 = 0.1;

pub(in crate::app) struct ReportBasemap {
    source: BaseMap,
    cache_dir: PathBuf,
    credit: Option<Attribution>,
    offline: bool,
}

impl ReportBasemap {
    pub(in crate::app) fn capture(manager: &MapManager, offline: bool) -> Self {
        Self {
            source: manager.base_map,
            cache_dir: manager.cache_dir().to_owned(),
            credit: manager.attribution(),
            offline,
        }
    }
}

pub(in crate::app) struct ReportMap {
    pub(in crate::app) image: image::RgbaImage,
    pub(in crate::app) credit: Option<Attribution>,
    pub(in crate::app) note: Option<&'static str>,
}

impl ReportMap {
    pub(super) fn render(
        points: impl Iterator<Item = Position>,
        basemap: ReportBasemap,
        cancel: &CancellationToken,
    ) -> Option<Self> {
        let (geometry, markers) = fit_nodes(points)?;
        if cancel.is_canceled() {
            return None;
        }
        let (tiles, missing, zoom) = load_tiles(geometry, &basemap, cancel);
        let mut image = image::RgbaImage::from_pixel(
            geometry.width,
            geometry.height,
            image::Rgba([232, 237, 240, 255]),
        );
        let width = geometry.width as usize;
        let height = geometry.height as usize;
        composite_tiles(&mut image, width, height, &geometry, zoom, &tiles, None);
        for marker in markers {
            if cancel.is_canceled() {
                return None;
            }
            draw_marker_dot(&mut image, width, height, marker, 6.0, 2.0, (29, 128, 219));
        }
        let note = if basemap.source == BaseMap::None {
            None
        } else if tiles.is_empty() {
            Some("Basemap unavailable. Radio locations are shown on a plain background.")
        } else if missing {
            Some("Some basemap tiles were unavailable.")
        } else {
            None
        };
        Some(Self {
            image,
            credit: (!tiles.is_empty()).then_some(basemap.credit).flatten(),
            note,
        })
    }

    pub(super) fn png_data_uri(&self) -> Result<String, String> {
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                self.image.as_raw(),
                self.image.width(),
                self.image.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| format!("Could not encode the report map: {error}"))?;
        Ok(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        ))
    }
}

fn fit_nodes(
    points: impl Iterator<Item = Position>,
) -> Option<(ViewportGeometry, Vec<(f32, f32)>)> {
    let mut points: Vec<_> = points
        .map(|point| {
            (
                lon_to_world_x(point.x(), 1.0).rem_euclid(1.0),
                lat_to_world_y(point.y().clamp(-85.051_128_78, 85.051_128_78), 1.0),
            )
        })
        .collect();
    points.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
    let first = points.first()?.0;
    let last = points.last()?.0;
    // Exclude the largest empty arc so radios across 180° appear next to each other.
    let mut largest_gap = 1.0 - (last - first);
    let mut start = first;
    for pair in points.windows(2) {
        let gap = pair[1].0 - pair[0].0;
        if gap > largest_gap {
            largest_gap = gap;
            start = pair[1].0;
        }
    }
    let span_x = 1.0 - largest_gap;
    let north = points
        .iter()
        .map(|point| point.1)
        .fold(f64::INFINITY, f64::min);
    let south = points
        .iter()
        .map(|point| point.1)
        .fold(f64::NEG_INFINITY, f64::max);
    let span_y = south - north;
    let inset = 1.0 - 2.0 * MAP_MARGIN;
    let world_size = (800.0 * inset / span_x)
        .min(480.0 * inset / span_y)
        .min(TILE_SIZE * 2.0_f64.powi(18));
    let width = (span_x * world_size / inset).ceil().clamp(320.0, 800.0) as u32;
    let height = (span_y * world_size / inset).ceil().clamp(220.0, 480.0) as u32;
    let geometry = ViewportGeometry {
        world_size,
        x0: (start + span_x / 2.0) * world_size - f64::from(width) / 2.0,
        y0: (north + south) / 2.0 * world_size - f64::from(height) / 2.0,
        width,
        height,
    };
    let markers = points
        .into_iter()
        .map(|(x, y)| {
            let x = if x < start { x + 1.0 } else { x };
            (
                (x * world_size - geometry.x0) as f32,
                (y * world_size - geometry.y0) as f32,
            )
        })
        .collect();
    Some((geometry, markers))
}

fn load_tiles(
    geometry: ViewportGeometry,
    basemap: &ReportBasemap,
    cancel: &CancellationToken,
) -> (HashMap<(i64, i64), image::RgbaImage>, bool, u8) {
    let mut tiles = HashMap::new();
    let Some(cache) = TileCache::new(&basemap.cache_dir, basemap.source) else {
        return (tiles, false, 0);
    };
    let zoom = (geometry.world_size / TILE_SIZE)
        .log2()
        .floor()
        .clamp(0.0, f64::from(basemap.source.max_zoom())) as u8;
    let world_tiles = 1_i64 << zoom;
    let to_tile = |pixel: f64| (pixel / geometry.world_size * world_tiles as f64).floor() as i64;
    let xs = to_tile(geometry.x0 + 0.5)..=to_tile(geometry.x0 + f64::from(geometry.width) - 0.5);
    let ys = to_tile(geometry.y0 + 0.5).max(0)
        ..=to_tile(geometry.y0 + f64::from(geometry.height) - 0.5).min(world_tiles - 1);

    // Give remote tiles a shared time budget. Cached tiles and markers are still
    // useful when the provider is slow or inaccessible.
    let deadline = Instant::now() + Duration::from_secs(8);
    let network_allowed = || {
        !basemap.offline
            && !cancel.is_canceled()
            && Instant::now() < deadline
            && download_tracker::control_state() == DownloadControlState::Running
    };
    let loader = network_allowed()
        .then(|| RasterLoader::new(&basemap.cache_dir, basemap.source))
        .flatten();
    let mut missing = false;
    for x in xs {
        for y in ys.clone() {
            if cancel.is_canceled() {
                return (tiles, missing, zoom);
            }
            let id = TileId {
                x: x.rem_euclid(world_tiles) as u32,
                y: y as u32,
                zoom,
            };
            let image = cache.image(tile_key(id)).or_else(|| {
                if network_allowed()
                    && let Load::Image(image) = loader.as_ref()?.fetch(id, network_allowed)
                {
                    return Some(image);
                }
                None
            });
            if let Some(image) = image {
                tiles.insert((x, y), image);
            } else {
                missing = true;
            }
        }
    }
    (tiles, missing, zoom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_an_antimeridian_pair_with_ten_percent_insets() {
        let points = [Position::new(179.8, 0.0), Position::new(-179.8, 0.0)];
        let (geometry, markers) = fit_nodes(points.into_iter()).unwrap();
        let width = geometry.width as f32;
        assert!((markers[0].0 - width * 0.9).abs() < 0.01);
        assert!((markers[1].0 - width * 0.1).abs() < 0.01);
        assert!(geometry.world_size > 500_000.0);
    }

    #[test]
    fn fits_a_single_radio_at_a_finite_scale() {
        let (geometry, markers) = fit_nodes([Position::new(-122.33, 47.6)].into_iter()).unwrap();
        assert!(geometry.world_size.is_finite());
        assert_eq!(
            markers,
            vec![(geometry.width as f32 / 2.0, geometry.height as f32 / 2.0)]
        );
    }

    #[test]
    fn paints_cached_basemap_and_radio_marker_offline() {
        let root = tempfile::tempdir().unwrap();
        let source = BaseMap::Road;
        let manager = MapManager::new(Default::default(), Some(root.path().to_path_buf()), source);
        let cache = TileCache::new(root.path(), source).unwrap();
        let position = Position::new(0.0, 0.0);
        let id = crate::slippy::TileId {
            x: 1 << 17,
            y: 1 << 17,
            zoom: 18,
        };
        let url = source.url(id);
        let color = image::Rgba([90, 120, 140, 255]);
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(256, 256, color)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert("cache-control", "public, max-age=3600".parse().unwrap());
        cache
            .store_fixture(
                &url,
                http_cache::HttpResponse {
                    body: png.into_inner(),
                    headers: (&headers).into(),
                    status: 200,
                    url: url.parse().unwrap(),
                    version: http_cache::HttpVersion::Http11,
                    metadata: None,
                },
            )
            .unwrap();
        let map = ReportMap::render(
            [position].into_iter(),
            ReportBasemap::capture(&manager, true),
            &CancellationToken::default(),
        )
        .unwrap();
        let x = map.image.width() / 2;
        let y = map.image.height() / 2;
        assert_eq!(*map.image.get_pixel(x + 20, y + 20), color);
        assert_eq!(*map.image.get_pixel(x, y), image::Rgba([29, 128, 219, 255]));
        assert!(map.credit.is_some());
        assert_eq!(map.note, Some("Some basemap tiles were unavailable."));
    }
}
