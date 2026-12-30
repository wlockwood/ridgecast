//! Shared viewport selection and cross-fade for the three generated raster layers.

use super::opacity_tiles::OpacityTiles;
use super::tiles::{self, FallbackPaint, OverlayBlendMode};
use std::collections::HashSet;
use walkers::{Position, Projector, Tile, TileId, Tiles};

pub(crate) trait RasterLayer: Tiles {
    fn cache(&self) -> &OpacityTiles;
    fn set_tiles(&mut self, visible: HashSet<TileId>, ring: HashSet<TileId>);
    fn prefetch(&mut self, id: TileId);
}

pub(crate) struct RasterView {
    visible: Vec<TileId>,
    ring: Vec<TileId>,
}

impl RasterView {
    pub(crate) fn new(northwest: Position, southeast: Position, zoom: u8) -> Self {
        let zoom = zoom.min(31);
        let (x0, y0) = tiles::lat_lon_to_tile(northwest.x(), northwest.y(), zoom);
        let (x1, y1) = tiles::lat_lon_to_tile(southeast.x(), southeast.y(), zoom);
        let min = (x0.min(x1), y0.min(y1));
        let max = (x0.max(x1), y0.max(y1));
        // An overview can span the entire world. Release old work before enumerating
        // anything if either axis exceeds the existing 21-tile display budget.
        if max.0 - min.0 > 20 || max.1 - min.1 > 20 {
            return Self {
                visible: Vec::new(),
                ring: Vec::new(),
            };
        }
        Self {
            visible: tiles::center_out_tiles(min, max)
                .into_iter()
                .map(|(x, y)| TileId { x, y, zoom })
                .collect(),
            ring: tiles::prefetch_ring(min, max, zoom, 1),
        }
    }

    pub(crate) fn paint(
        &self,
        ui: &egui::Ui,
        projector: &Projector,
        layer: &mut impl RasterLayer,
        blend: OverlayBlendMode,
    ) {
        layer.set_tiles(
            self.visible.iter().copied().collect(),
            self.ring.iter().copied().collect(),
        );
        for &id in &self.visible {
            let TileId { x, y, zoom } = id;
            let (west, north) = tiles::tile_to_lat_lon(x, y, zoom);
            let (east, south) = tiles::tile_to_lat_lon(x + 1, y + 1, zoom);
            let rect = egui::Rect::from_min_max(
                projector.project(Position::new(west, north)).to_pos2(),
                projector.project(Position::new(east, south)).to_pos2(),
            );
            if !ui.is_rect_visible(rect) {
                continue;
            }
            let piece = layer.at(id);
            let cache = layer.cache();
            let fade = if piece.is_some() {
                cache.fade(&id)
            } else {
                0.0
            };
            if fade < 1.0
                && let Some(previous) = cache.previous_zoom()
            {
                tiles::render_retained_fallback(
                    ui,
                    id,
                    previous,
                    rect,
                    FallbackPaint::fading_out(blend, fade),
                    |id| cache.get_tile(id).cloned(),
                    |id, r, uv, opacity| cache.multiply_callback_uv(id, r, uv, opacity),
                );
            }
            if let Some(piece) = piece {
                if blend == OverlayBlendMode::Multiply {
                    if let Some(callback) = cache.multiply_callback(id, rect, fade) {
                        ui.painter().add(callback);
                    }
                } else {
                    let Tile::Raster(texture) = piece.tile;
                    ui.painter()
                        .image(texture.id(), rect, piece.uv, tiles::fade_tint(fade));
                }
            }
        }
        // Ring work must never displace the visible requests above.
        for &id in &self.ring {
            layer.prefetch(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corner(x: u32, y: u32) -> Position {
        let (lon, lat) = tiles::tile_to_lat_lon(x, y, 10);
        Position::new(lon, lat)
    }

    #[test]
    fn viewport_limits_tile_count_and_prioritizes_center() {
        let view = RasterView::new(corner(30, 40), corner(50, 60), 10);
        assert_eq!(view.visible.len(), 21 * 21);
        assert_eq!(
            view.visible[0],
            TileId {
                x: 40,
                y: 50,
                zoom: 10
            }
        );
        assert_eq!(view.ring.len(), 23 * 23 - 21 * 21);
        assert!(view.ring.iter().all(|id| !view.visible.contains(id)));
        for end in [corner(51, 60), corner(50, 61)] {
            let overview = RasterView::new(corner(30, 40), end, 10);
            assert!(overview.visible.is_empty() && overview.ring.is_empty());
        }
    }

    #[test]
    fn viewport_clamps_the_eastern_world_edge_to_the_last_tile() {
        let view = RasterView::new(
            corner(1023, 320),
            Position::new(180.0, corner(0, 320).y()),
            10,
        );
        assert_eq!(
            view.visible,
            [TileId {
                x: 1023,
                y: 320,
                zoom: 10
            }]
        );
    }
}
