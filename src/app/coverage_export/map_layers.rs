//! Capture the rendered map layers without reading back the window or its GPU textures.

use super::{
    ExportRequest, TILE_SIZE, ViewportGeometry, blend_overlay, draw_font_mesh_cancellable,
};
use crate::app::RidgeCastApp;
use crate::app::coverage_mesh::{coverage_alpha, pattern_glyph};
use crate::app::vector_render::{VectorFrame, VectorPaint};
use crate::export_job::ExportControl;
use crate::map::tiles::{OverlayBlendMode, for_each_retained_piece, whole_tile_uv};
use egui::{Color32, Pos2, Rect, Vec2, pos2};
use std::sync::Arc;
use walkers::TileId;

#[derive(Default)]
pub(super) struct MapLayers {
    raster: Vec<RasterPiece>,
    vectors: Option<Arc<VectorFrame>>,
    pub(super) coverage: CoverageStyle,
}

#[derive(Clone, Copy)]
pub(super) struct CoverageStyle {
    pub(super) opacity: f32,
    pub(super) blend: OverlayBlendMode,
    pub(super) patterns: bool,
}

impl Default for CoverageStyle {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            blend: OverlayBlendMode::Normal,
            patterns: false,
        }
    }
}

struct RasterPiece {
    rect: Rect,
    uv: Rect,
    pixels: Arc<[u8]>,
    blend: OverlayBlendMode,
}

impl MapLayers {
    pub(super) fn capture(app: &RidgeCastApp, geometry: ViewportGeometry, map_zoom: f64) -> Self {
        let mut layers = Self {
            coverage: CoverageStyle {
                opacity: app.coverage_settings.opacity,
                blend: app.coverage_settings.blend_mode,
                patterns: app.coverage_settings.use_patterns && app.dragging_node.is_none(),
            },
            vectors: app
                .effective_show_vector_overlays()
                .then(|| app.vectors.render.ready_frame())
                .flatten(),
            ..Self::default()
        };
        let zoom = map_zoom.round() as u8;
        if app.layers.show_srtm_options
            && app.layers.terrain_opacity > 0.0
            && let Some(tiles) = &app.map_manager.srtm_tiles
        {
            layers.capture_raster(
                geometry,
                zoom,
                tiles.previous_zoom(),
                app.layers.terrain_blend_mode,
                |id| tiles.painted_rgba(id),
            );
        }
        if app.effective_show_land_cover_overlay()
            && app.layers.land_cover_opacity > 0.0
            && let Some(tiles) = &app.map_manager.land_cover_tiles
        {
            layers.capture_raster(
                geometry,
                zoom,
                tiles.previous_zoom(),
                app.layers.land_cover_blend_mode,
                |id| tiles.painted_rgba(id),
            );
        }
        if app.effective_show_dsm_overlay()
            && app.layers.dsm_overlay_opacity > 0.0
            && let Some(tiles) = &app.map_manager.dsm_tiles
        {
            layers.capture_raster(
                geometry,
                zoom,
                tiles.previous_zoom(),
                app.layers.dsm_blend_mode,
                |id| tiles.painted_rgba(id),
            );
        }
        layers
    }

    fn capture_raster(
        &mut self,
        geometry: ViewportGeometry,
        zoom: u8,
        previous_zoom: Option<u8>,
        blend: OverlayBlendMode,
        pixels: impl Fn(TileId) -> Option<Arc<[u8]>>,
    ) {
        let (left, top, right, bottom) = super::tile_range(&geometry, zoom);
        // Match the map's cap on visible terrain tiles, even for an oversized window.
        if right - left > 20 || bottom - top > 20 {
            return;
        }
        let side = geometry.world_size / 2.0_f64.powi(i32::from(zoom));
        let tile_edge = |x, y| {
            pos2(
                (x as f64 * side - geometry.x0) as f32,
                (y as f64 * side - geometry.y0) as f32,
            )
        };
        let viewport = Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(geometry.width as f32, geometry.height as f32),
        );
        for y in top..=bottom {
            for x in left..=right {
                let id = TileId {
                    x: x as u32,
                    y: y as u32,
                    zoom,
                };
                let rect = Rect::from_min_max(tile_edge(x, y), tile_edge(x + 1, y + 1));
                if let Some(pixels) = pixels(id) {
                    self.raster.push(RasterPiece {
                        rect,
                        uv: whole_tile_uv(),
                        pixels,
                        blend,
                    });
                } else if let Some(previous_zoom) = previous_zoom {
                    for_each_retained_piece(id, previous_zoom, rect, |donor, rect, uv| {
                        if rect.intersects(viewport)
                            && let Some(pixels) = pixels(donor)
                        {
                            self.raster.push(RasterPiece {
                                rect,
                                uv,
                                pixels,
                                blend,
                            });
                        }
                    });
                }
            }
        }
    }

    pub(super) fn draw(&self, canvas: &mut [u8], request: &ExportRequest) -> Result<(), String> {
        request.control.check()?;
        for piece in &self.raster {
            piece.draw(canvas, request.geometry, &request.control)?;
        }
        if let Some(frame) = &self.vectors {
            draw_vectors(canvas, request, frame)?;
        }
        Ok(())
    }

    pub(super) fn draw_coverage_patterns(
        &self,
        canvas: &mut [u8],
        request: &ExportRequest,
    ) -> Result<(), String> {
        if self.coverage.opacity <= 0.0 || request.hexes.is_empty() {
            return Ok(());
        }
        let font = egui::FontId::monospace(14.0 * request.scale);
        let (mut text, glyphs) = TextRaster::new(|fonts| {
            [".", ":", "+", "#", "█", "?"].map(|glyph| {
                (
                    glyph,
                    fonts.layout_no_wrap(glyph.to_owned(), font.clone(), Color32::WHITE),
                )
            })
        });
        let clip = Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(
                request.geometry.width as f32,
                request.geometry.height as f32,
            ),
        )
        .expand(font.size);
        for cell in request.hexes.iter().filter(|cell| cell.polygon.len() >= 3) {
            request.control.check()?;
            let alpha = coverage_alpha(cell.color_rgba.3, self.coverage.opacity);
            if alpha == 0 {
                continue;
            }
            let (lat, lon) = cell.polygon.iter().fold((0.0, 0.0), |(lat, lon), point| {
                (lat + point.0, lon + point.1)
            });
            let count = cell.polygon.len() as f64;
            let (x, y) = request.geometry.to_pixel(lon / count, lat / count);
            let center = pos2(x, y);
            if clip.contains(center)
                && let Some((_, galley)) = glyphs
                    .iter()
                    .find(|(glyph, _)| *glyph == pattern_glyph(cell))
            {
                text.draw(
                    canvas,
                    request,
                    center - galley.rect.center().to_vec2(),
                    galley,
                    Color32::from_white_alpha(alpha),
                );
            }
        }
        request.control.check()
    }
}

impl RasterPiece {
    fn draw(
        &self,
        canvas: &mut [u8],
        geometry: ViewportGeometry,
        control: &ExportControl,
    ) -> Result<(), String> {
        let (xs, ys) = pixel_ranges(self.rect, geometry);
        let step = self.uv.size() / self.rect.size() * TILE_SIZE as f32;
        let start = self.uv.min.to_vec2() * TILE_SIZE as f32;
        for y in ys {
            control.check()?;
            let v = start.y + (y as f32 + 0.5 - self.rect.min.y) * step.y;
            for x in xs.clone() {
                let u = start.x + (x as f32 + 0.5 - self.rect.min.x) * step.x;
                let [r, g, b, a] = self.sample(u, v);
                let offset = (y * geometry.width as usize + x) * 4;
                let destination = &mut canvas[offset..offset + 4];
                if self.blend == OverlayBlendMode::Normal {
                    blend_premultiplied(destination, [r, g, b, a]);
                } else if a > 0.0 {
                    blend_overlay(
                        destination,
                        (
                            r.round() as u8,
                            g.round() as u8,
                            b.round() as u8,
                            a.round() as u8,
                        ),
                        self.blend,
                    );
                }
            }
        }
        Ok(())
    }

    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let last = TILE_SIZE - 1;
        let x = (u - 0.5).clamp(0.0, last as f32);
        let y = (v - 0.5).clamp(0.0, last as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(last), (y0 + 1).min(last));
        let (fx, fy) = (x.fract(), y.fract());
        let tiles = self.pixels.as_chunks::<4>().0;
        let mut out = [0.0; 4];
        for (x, y, weight) in [
            (x0, y0, (1.0 - fx) * (1.0 - fy)),
            (x1, y0, fx * (1.0 - fy)),
            (x0, y1, (1.0 - fx) * fy),
            (x1, y1, fx * fy),
        ] {
            let [r, g, b, a] = tiles[y * TILE_SIZE + x];
            // Normal map textures interpolate premultiplied colors. This keeps
            // transparent water and no-data pixels from darkening their edges.
            let rgb_weight = if self.blend == OverlayBlendMode::Normal {
                weight * f32::from(a) / 255.0
            } else {
                weight
            };
            for (destination, source) in out.iter_mut().zip([r, g, b]) {
                *destination += f32::from(source) * rgb_weight;
            }
            out[3] += f32::from(a) * weight;
        }
        out
    }
}

fn pixel_ranges(
    rect: Rect,
    geometry: ViewportGeometry,
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    (
        pixel_edge(rect.min.x, geometry.width)..pixel_edge(rect.max.x, geometry.width),
        pixel_edge(rect.min.y, geometry.height)..pixel_edge(rect.max.y, geometry.height),
    )
}

fn pixel_edge(value: f32, limit: u32) -> usize {
    (value - 0.5).ceil().clamp(0.0, limit as f32) as usize
}

fn blend_premultiplied(destination: &mut [u8], [r, g, b, a]: [f32; 4]) {
    if a > 0.0 {
        let retained = 1.0 - a / 255.0;
        for (destination, source) in destination.iter_mut().zip([r, g, b]) {
            *destination = (source + f32::from(*destination) * retained).round() as u8;
        }
    }
}

fn draw_vectors(
    canvas: &mut [u8],
    request: &ExportRequest,
    frame: &VectorFrame,
) -> Result<(), String> {
    let to_pixel = |pos: Pos2| Pos2::ZERO + (pos - frame.origin) * request.scale;
    let (mut text, galleys) = TextRaster::new(|fonts| {
        frame
            .items()
            .filter_map(|item| match item {
                VectorPaint::Label { text, .. } => Some(fonts.layout_no_wrap(
                    text.to_owned(),
                    egui::FontId::proportional(11.0 * request.scale),
                    Color32::WHITE,
                )),
                VectorPaint::Mesh(_) => None,
            })
            .collect::<Vec<_>>()
    });
    let mut galleys = galleys.iter();
    for item in frame.items() {
        request.control.check()?;
        match item {
            VectorPaint::Mesh(mesh) => {
                for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
                    request.control.check()?;
                    let vertices = [a, b, c].map(|index| mesh.vertices[index as usize]);
                    let positions = vertices.map(|vertex| to_pixel(vertex.pos));
                    let colors = vertices.map(|vertex| vertex.color.to_array().map(f32::from));
                    draw_triangle(canvas, request, positions, colors)?;
                }
            }
            VectorPaint::Label {
                position, color, ..
            } => {
                if let Some(galley) = galleys.next() {
                    text.draw(
                        canvas,
                        request,
                        to_pixel(position) - egui::vec2(0.0, galley.size().y),
                        galley,
                        color,
                    );
                }
            }
        }
    }
    request.control.check()
}

fn draw_triangle(
    canvas: &mut [u8],
    request: &ExportRequest,
    [a, b, c]: [Pos2; 3],
    colors: [[f32; 4]; 3],
) -> Result<(), String> {
    let cross = |u: Vec2, v: Vec2| u.x * v.y - u.y * v.x;
    let area = cross(b - a, c - a);
    if !area.is_finite() || area == 0.0 {
        return Ok(());
    }
    let (_, ys) = pixel_ranges(Rect::from_points(&[a, b, c]), request.geometry);
    let edges = [(b, c), (c, a), (a, b)];
    for y in ys {
        request.control.check()?;
        let py = y as f32 + 0.5;
        let (mut left, mut right) = (f32::INFINITY, f32::NEG_INFINITY);
        for (from, to) in edges {
            // Intersect half-open edges so neighboring triangles share a seam
            // without gaps or a double blend. Only scan pixels in the span.
            let (low, high) = if from.y <= to.y {
                (from, to)
            } else {
                (to, from)
            };
            if low.y <= py && py < high.y {
                let x = low.x + (py - low.y) / (high.y - low.y) * (high.x - low.x);
                left = left.min(x);
                right = right.max(x);
            }
        }
        for x in pixel_edge(left, request.geometry.width)..pixel_edge(right, request.geometry.width)
        {
            let sample = pos2(x as f32 + 0.5, py);
            let weights = edges.map(|(from, to)| cross(to - from, sample - from) / area);
            let color = std::array::from_fn(|channel| {
                weights
                    .iter()
                    .zip(colors)
                    .map(|(weight, color)| weight * color[channel])
                    .sum::<f32>()
            });
            let offset = (y * request.geometry.width as usize + x) * 4;
            blend_premultiplied(&mut canvas[offset..offset + 4], color);
        }
    }
    Ok(())
}

struct TextRaster {
    atlas: egui::ColorImage,
    tessellator: egui::epaint::Tessellator,
    mesh: egui::Mesh,
}

impl TextRaster {
    // Large exports must not hold the live font lock while laying out map text.
    fn new<T>(layout: impl FnOnce(&mut egui::epaint::text::FontsView<'_>) -> T) -> (Self, T) {
        let ctx = egui::Context::default();
        crate::app::ui::fonts::install(&ctx);
        ctx.begin_pass(egui::RawInput::default());
        let (laid_out, atlas) = ctx.fonts_mut(|fonts| (layout(fonts), fonts.image()));
        ctx.end_pass().textures_delta.clear();
        let tessellator =
            egui::epaint::Tessellator::new(1.0, Default::default(), atlas.size, Default::default());
        (
            Self {
                atlas,
                tessellator,
                mesh: egui::Mesh::default(),
            },
            laid_out,
        )
    }

    fn draw(
        &mut self,
        canvas: &mut [u8],
        request: &ExportRequest,
        position: Pos2,
        galley: &Arc<egui::Galley>,
        color: Color32,
    ) {
        self.mesh.clear();
        self.tessellator.tessellate_shape(
            egui::Shape::Text(
                egui::epaint::TextShape::new(position, galley.clone(), Color32::WHITE)
                    .with_override_text_color(color),
            ),
            &mut self.mesh,
        );
        draw_font_mesh_cancellable(
            canvas,
            request.geometry.width as usize,
            request.geometry.height as usize,
            &self.mesh,
            &self.atlas,
            Some(&request.control.flag),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::HexCell;
    use crate::app::vector_render::VectorRenderCache;
    use crate::map::tiles::BaseMap;
    use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};

    fn pixels(color: [u8; 4]) -> Arc<[u8]> {
        color.repeat(TILE_SIZE * TILE_SIZE).into()
    }

    #[test]
    fn coverage_export_composites_map_layers_before_styled_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layers.png");
        let geometry = ViewportGeometry {
            world_size: 2048.0,
            x0: 1050.0,
            y0: 1100.0,
            width: 200,
            height: 128,
        };
        let mut map_layers = MapLayers {
            coverage: CoverageStyle {
                opacity: 0.5,
                blend: OverlayBlendMode::Multiply,
                patterns: false,
            },
            ..Default::default()
        };
        for (color, mode) in [
            ([100, 180, 220, 255], OverlayBlendMode::Normal),
            ([60, 20, 0, 51], OverlayBlendMode::Normal),
            ([255, 128, 255, 255], OverlayBlendMode::Multiply),
        ] {
            let tile = pixels(color);
            map_layers.capture_raster(geometry, 1, None, mode, |_| Some(tile.clone()));
        }
        let polygon = [(40.0, 30.0), (160.0, 30.0), (160.0, 90.0), (40.0, 90.0)].map(|(x, y)| {
            let (lon, lat) = geometry.to_lon_lat(x, y);
            (lat, lon)
        });
        let mut request = ExportRequest {
            path: Some(path.clone()),
            geometry,
            base_map: BaseMap::None,
            map_layers,
            hexes: Arc::new(vec![HexCell {
                polygon: polygon.into(),
                color_rgba: (0, 128, 255, 200),
                snr_db: 25.0,
                unavailable_offline: false,
                best_unit: None,
            }]),
            stats_hexes: Arc::default(),
            legend_signal_bands: None,
            legend_population: None,
            links: Vec::new(),
            markers: Vec::new(),
            labels: Vec::new(),
            scale: 4.0,
            offline: true,
            legend: None,
            stats: None,
            copy_to_clipboard: false,
            control: Default::default(),
        };
        let (sender, _receiver) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        super::super::render_blocking(&request, &sender, &ctx).unwrap();
        let image = image::open(&path).unwrap().to_rgba8();
        assert_eq!(image.get_pixel(20, 60).0, [92, 74, 176, 255]);
        assert_eq!(image.get_pixel(100, 60).0, [56, 60, 176, 255]);

        request.map_layers.coverage.patterns = true;
        super::super::render_blocking(&request, &sender, &ctx).unwrap();
        let patterned = image::open(&path).unwrap().to_rgba8();
        assert_eq!(patterned.get_pixel(20, 60), image.get_pixel(20, 60));
        assert!(
            patterned
                .enumerate_pixels()
                .any(|(x, y, pixel)| { pixel != image.get_pixel(x, y) && pixel.0[0] > 56 })
        );

        // Check the ready map vector frame from a nonzero screen origin.
        let rect = Rect::from_min_size(pos2(330.0, 200.0), egui::vec2(50.0, 32.0));
        let (lon, lat) = geometry.to_lon_lat(100.0, 64.0);
        let mut memory = walkers::MapMemory::default();
        memory.set_zoom(1.0).unwrap();
        let projector = walkers::Projector::new(rect, &memory, walkers::Position::new(lon, lat));
        let point = |x, y| {
            let (lon, lat) = geometry.to_lon_lat(x, y);
            (lat, lon)
        };
        let (lat, lon) = point(156.0, 106.0);
        let overlays = [VectorOverlay {
            stroke_color: [255, 0, 180, 255],
            stroke_width: 2.0,
            features: Arc::new(vec![
                VectorFeature {
                    name: None,
                    geometry: VectorGeometry::LineString {
                        points: vec![point(40.0, 110.0), point(128.0, 110.0)],
                    },
                },
                VectorFeature {
                    name: Some("A".to_string()),
                    geometry: VectorGeometry::Point { lat, lon },
                },
            ]),
            ..Default::default()
        }];
        let mut cache = VectorRenderCache::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        request.map_layers.vectors = loop {
            if let Some(frame) = cache.frame(&overlays, &projector, rect, &ctx) {
                break Some(frame);
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        super::super::render_blocking(&request, &sender, &ctx).unwrap();
        let with_vectors = image::open(path).unwrap().to_rgba8();
        assert_eq!(with_vectors.get_pixel(84, 110).0, [255, 0, 180, 255]);
        assert!(
            with_vectors
                .enumerate_pixels()
                .any(|(x, y, pixel)| { x > 183 && y < 79 && pixel != patterned.get_pixel(x, y) })
        );
    }

    #[test]
    fn retained_parent_uses_the_same_uv_quadrant_in_a_scaled_export() {
        let geometry = ViewportGeometry {
            world_size: 2048.0,
            x0: 1200.0,
            y0: 1100.0,
            width: 4,
            height: 4,
        };
        let mut layers = MapLayers::default();
        let mut parent = [80, 160, 220, 255].repeat(TILE_SIZE * TILE_SIZE);
        for row in parent.as_chunks_mut::<{ TILE_SIZE * 4 }>().0 {
            row[..TILE_SIZE * 2].fill(0);
        }
        let parent: Arc<[u8]> = parent.into();
        layers.capture_raster(geometry, 1, Some(0), OverlayBlendMode::Normal, |id| {
            (id.zoom == 0).then(|| parent.clone())
        });
        assert_eq!(layers.raster.len(), 1);
        let mut canvas = vec![255; 4 * 4 * 4];
        layers.raster[0]
            .draw(&mut canvas, geometry, &ExportControl::default())
            .unwrap();
        assert!(
            canvas
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&color| color == [80, 160, 220, 255])
        );
    }
}
