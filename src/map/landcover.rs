//! Custom Land Cover map tile rendering for the Walkers map library.
//!
//! This module provides a tile source (`LandCoverTiles`) that generates
//! land cover visualizations on the fly from the decoded NLCD tiles the
//! `LandCoverManager` already holds (the attribution below matches). Rendering is
//! cache-only and never starts a download.

use crate::engine::landcover::{LandCoverClass, LandCoverManager};
use egui::{ColorImage, Context};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use walkers::{TileId, TilePiece, Tiles, sources::Attribution};

const LAND_COVER_TILE_PIXELS: usize = 256;

/// Samples per tile side at a zoom level; the 256-pixel image is a nearest-neighbour
/// expansion of this grid, so zoomed-out tiles do far fewer land-cover lookups.
fn land_cover_sample_grid_size(zoom: u8) -> usize {
    match zoom {
        0..=5 => 32,
        6..=7 => 64,
        8..=9 => 128,
        _ => LAND_COVER_TILE_PIXELS,
    }
}

/// A custom `walkers::Tiles` provider that synthesizes land cover map tiles asynchronously.
pub struct LandCoverTiles {
    land_cover_manager: Arc<LandCoverManager>,
    opacity: f32,
    data_revision: usize,
    tiles: super::opacity_tiles::OpacityTiles,
}

impl LandCoverTiles {
    pub fn new(land_cover_manager: Arc<LandCoverManager>, egui_ctx: Context) -> Self {
        let data_revision = land_cover_manager.data_revision();
        Self {
            land_cover_manager,
            opacity: 0.5,
            data_revision,
            tiles: super::opacity_tiles::OpacityTiles::new(egui_ctx, 1),
        }
    }

    /// Converts a Walkers Tile ID (Web Mercator x,y,zoom) into geographic coordinates (Longitude, Latitude).
    fn tile_to_lonlat(x: u32, y: u32, zoom: u8) -> (f64, f64) {
        let n = 2.0_f64.powi(zoom as i32);
        let lon_deg = x as f64 / n * 360.0 - 180.0;
        let lat_rad = (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n))
            .sinh()
            .atan();
        let lat_deg = lat_rad.to_degrees();
        (lon_deg, lat_deg)
    }

    /// Generates a single 256x256 pixel image for a given tile based on Land Cover data.
    ///
    /// Runs on a worker thread. Returns `None` when `version` no longer equals
    /// `expected_version` (the tile was superseded). No-data cells stay transparent.
    fn render_tile(
        tile_id: TileId,
        lcm: Arc<LandCoverManager>,
        opacity: f32,
        version: Arc<AtomicUsize>,
        expected_version: usize,
    ) -> Option<ColorImage> {
        let (lon_min, lat_max) = Self::tile_to_lonlat(tile_id.x, tile_id.y, tile_id.zoom);
        let (lon_max, lat_min) = Self::tile_to_lonlat(tile_id.x + 1, tile_id.y + 1, tile_id.zoom);
        let bounds = crate::engine::terrain::RasterBounds {
            north: lat_max,
            south: lat_min,
            west: lon_min,
            east: lon_max,
        };

        // Snapshot every decoded one-degree tile intersecting this map tile.
        // Map rendering never starts downloads; those remain explicit user/data
        // operations. Corner-only probing misses tiles wholly inside a low-zoom
        // Web Mercator tile.
        let mut cached_lc_tiles = Vec::new();
        for lat in lat_min.floor() as i32..=lat_max.floor() as i32 {
            for lon in lon_min.floor() as i32..=lon_max.floor() as i32 {
                if let Some(tile) = lcm.loaded_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5)
                    && !cached_lc_tiles
                        .iter()
                        .any(|cached: &Arc<_>| Arc::ptr_eq(cached, &tile))
                {
                    cached_lc_tiles.push(tile);
                }
            }
        }

        let width = LAND_COVER_TILE_PIXELS;
        let height = LAND_COVER_TILE_PIXELS;
        let mut pixels = vec![egui::Color32::TRANSPARENT; width * height];
        let sample_size = land_cover_sample_grid_size(tile_id.zoom);
        let mut samples = vec![0u8; sample_size * sample_size];

        for sy in 0..sample_size {
            if sy % 8 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            #[cfg(test)]
            crate::map::opacity_test_support::sampled("landcover", tile_id, sample_size);
            let lat = super::mercator_latitude(bounds, sy as f64 / (sample_size - 1) as f64);
            for sx in 0..sample_size {
                let lon = lon_min + (lon_max - lon_min) * (sx as f64 / (sample_size - 1) as f64);
                let mut class_val = 0;
                for tile in &cached_lc_tiles {
                    if tile.contains(lat, lon) {
                        class_val = tile.get_pixel(lat, lon);
                        break;
                    }
                }
                samples[sy * sample_size + sx] = class_val;
            }
        }

        // Land-cover classes are categorical, so nearest-neighbor expansion
        // preserves class boundaries while reducing low-zoom lookups by up to 64x.
        for py in 0..height {
            if py % 32 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            let sy = py * (sample_size - 1) / (height - 1);
            for px in 0..width {
                let sx = px * (sample_size - 1) / (width - 1);
                let class_val = samples[sy * sample_size + sx];
                let class = LandCoverClass::from_value(class_val);
                let color = class.color();

                // Draw as a transparent overlay
                if class != LandCoverClass::NoData {
                    pixels[py * width + px] = egui::Color32::from_rgba_unmultiplied(
                        color[0],
                        color[1],
                        color[2],
                        (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
                    );
                }
            }
        }

        Some(ColorImage::new([width, height], pixels))
    }

    pub fn multiply_callback(
        &self,
        tile_id: TileId,
        rect: egui::Rect,
    ) -> Option<egui::PaintCallback> {
        self.tiles.multiply_callback(tile_id, rect)
    }

    pub fn multiply_callback_uv(
        &self,
        tile_id: TileId,
        rect: egui::Rect,
        uv: egui::Rect,
    ) -> Option<egui::PaintCallback> {
        self.tiles.multiply_callback_uv(tile_id, rect, uv)
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let opacity = opacity.clamp(0.0, 1.0);
        if (self.opacity - opacity).abs() > f32::EPSILON {
            self.opacity = opacity;
            self.tiles.invalidate_paint();
        }
    }

    pub fn set_visible_tiles(&mut self, visible_tiles: HashSet<TileId>) {
        let revision = self.land_cover_manager.data_revision();
        if self.data_revision != revision {
            self.data_revision = revision;
            self.tiles.invalidate_content();
        }
        self.tiles.set_visible(visible_tiles);
    }

    pub fn get_tile(&self, id: &TileId) -> Option<&walkers::Tile> {
        self.tiles.get_tile(id)
    }

    pub fn previous_zoom(&self) -> Option<u8> {
        self.tiles.previous_zoom()
    }

    pub(crate) fn painted_rgba(&self, id: TileId) -> Option<Arc<[u8]>> {
        self.tiles.painted_rgba(id)
    }
}

impl Tiles for LandCoverTiles {
    fn at(&mut self, tile_id: TileId) -> Option<TilePiece> {
        let manager = self.land_cover_manager.clone();
        let alpha = (self.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.tiles.at(tile_id, alpha, move |version, expected| {
            // Rendered fully opaque; the user's opacity is applied as `alpha` at paint time.
            Self::render_tile(tile_id, manager, 1.0, version, expected)
        })
    }

    fn attribution(&self) -> Attribution {
        Attribution {
            text: "NLCD / Esri Land Cover",
            url: "https://livingatlas.arcgis.com/landcover/",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn tile_size(&self) -> u32 {
        256
    }
}

#[cfg(test)]
mod tests {
    use super::{LandCoverTiles, land_cover_sample_grid_size};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use walkers::TileId;

    #[test]
    fn broad_land_cover_views_use_bounded_sample_grids() {
        assert_eq!(land_cover_sample_grid_size(4), 32);
        assert_eq!(land_cover_sample_grid_size(6), 64);
        assert_eq!(land_cover_sample_grid_size(8), 128);
        assert_eq!(land_cover_sample_grid_size(10), 256);
    }

    #[test]
    fn opacity_change_advances_the_multiply_texture_revision() {
        let cache = std::env::temp_dir().join(format!(
            "ridgecast-landcover-opacity-test-{}",
            std::process::id()
        ));
        let manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            cache.clone(),
        )));
        let mut tiles = LandCoverTiles::new(manager, egui::Context::default());

        assert_eq!(tiles.tiles.generation_version.load(Ordering::Relaxed), 0);
        tiles.set_opacity(0.25);
        assert_eq!(tiles.tiles.generation_version.load(Ordering::Relaxed), 1);
        tiles.set_opacity(0.25);
        assert_eq!(tiles.tiles.generation_version.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(cache);
    }

    #[test]
    fn viewport_rendering_never_starts_land_cover_downloads() {
        let cache = std::env::temp_dir().join(format!(
            "ridgecast-landcover-cache-only-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ));
        let manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            cache.clone(),
        )));
        let version = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let image = LandCoverTiles::render_tile(
            TileId {
                x: 2,
                y: 5,
                zoom: 4,
            },
            manager.clone(),
            0.5,
            version,
            0,
        );

        assert!(image.is_some());
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(cache);
    }

    #[test]
    fn changed_land_cover_opacity_cancels_stale_generation_on_a_bounded_pool() {
        let cache = std::env::temp_dir().join(format!(
            "ridgecast-landcover-opacity-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ));
        let manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            cache.clone(),
        )));
        let mut tiles = LandCoverTiles::new(manager, egui::Context::default());
        assert_eq!(
            tiles
                .tiles
                .pool
                .as_ref()
                .expect("land-cover overlay pool should initialize")
                .current_num_threads(),
            tiles.tiles.worker_count
        );

        let first = HashSet::from([TileId {
            x: 1,
            y: 2,
            zoom: 4,
        }]);
        tiles.set_visible_tiles(first.clone());
        let first_version = tiles.tiles.generation_version.load(Ordering::Relaxed);
        tiles.set_visible_tiles(first);
        assert_eq!(
            tiles.tiles.generation_version.load(Ordering::Relaxed),
            first_version
        );

        tiles.set_opacity(0.8);

        assert!(
            tiles.tiles.generation_version.load(Ordering::Relaxed) > first_version,
            "changed opacity must invalidate queued land cover rendering"
        );

        drop(tiles);
        let _ = std::fs::remove_dir_all(cache);
    }

    #[test]
    fn land_cover_uses_mercator_latitude_for_broad_zoom_tiles() {
        // Broad zoom tile: zoom 2, y = 1.
        let (lon_min, lat_max) = LandCoverTiles::tile_to_lonlat(1, 1, 2);
        let (lon_max, lat_min) = LandCoverTiles::tile_to_lonlat(2, 2, 2);
        let bounds = crate::engine::terrain::RasterBounds {
            north: lat_max,
            south: lat_min,
            west: lon_min,
            east: lon_max,
        };
        // Linear midpoint
        let linear_mid = (lat_max + lat_min) / 2.0;
        // Mercator midpoint
        let mercator_mid = crate::map::mercator_latitude(bounds, 0.5);
        // At zoom 2, y=1, the midpoint differs by ~7.7 degrees between linear and Mercator
        assert!((mercator_mid - linear_mid).abs() > 5.0);
        assert!((mercator_mid - 40.979).abs() < 0.1);
    }
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "landcover/opacity_oracle.rs"]
mod opacity_oracle;

#[cfg(test)]
#[path = "landcover/opacity_tests.rs"]
mod opacity_tests;
