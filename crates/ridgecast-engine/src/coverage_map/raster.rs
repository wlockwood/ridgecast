//! Rasterising a scene: cells, basemap tiles, site markers, labels and legend.

use super::{Extent, MapStyle, Scene, Shape};
use crate::basemap::{BaseMap, fetch_tile_image};
use ab_glyph::{Font, FontRef, ScaleFont, point};
use image::{Rgba, RgbaImage};
use std::collections::HashMap;
use std::f64::consts::PI;

/// Keeps one export polite to the public tile servers.
const MAX_TILES: u64 = 80;
const MAX_PIXELS: f64 = 32_000_000.0;
const TILE: f64 = 256.0;
const INK: [u8; 3] = [25, 28, 32];
pub(super) const MERCATOR_LATITUDE_LIMIT: f64 = 85.0511287798066;

#[derive(Clone, Copy, Debug)]
pub(super) enum Projection {
    /// Web tiles and web maps.
    Mercator,
    /// Plain latitude/longitude, which a KML ground overlay expects.
    PlateCarree,
}

/// A geographic rectangle mapped onto pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct Canvas {
    projection: Projection,
    /// Pixels per unit of projected world.
    scale: f64,
    x0: f64,
    y0: f64,
    pub(super) width: u32,
    pub(super) height: u32,
}

fn world_x(lon: f64) -> f64 {
    (lon + 180.0) / 360.0
}

fn mercator_y(lat: f64) -> f64 {
    let lat = lat
        .clamp(-MERCATOR_LATITUDE_LIMIT, MERCATOR_LATITUDE_LIMIT)
        .to_radians();
    (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / PI) / 2.0
}

impl Canvas {
    pub(super) fn new(extent: Extent, long_side: u32, projection: Projection) -> Self {
        let y = |lat: f64| match projection {
            Projection::Mercator => mercator_y(lat),
            // Equal ground scale east-west and north-south at the middle latitude.
            Projection::PlateCarree => {
                let middle = ((extent.north + extent.south) / 2.0).to_radians().cos();
                (90.0 - lat) / (360.0 * middle.max(0.05))
            }
        };
        let (x0, x1) = (world_x(extent.west), world_x(extent.east));
        let (y0, y1) = (y(extent.north), y(extent.south));
        let (dx, dy) = (x1 - x0, y1 - y0);
        let mut scale = f64::from(long_side) / dx.max(dy);
        let pixels = dx * dy * scale * scale;
        if pixels > MAX_PIXELS {
            scale *= (MAX_PIXELS / pixels).sqrt();
        }
        Self {
            projection,
            scale,
            x0,
            y0,
            width: (dx * scale).round().max(1.0) as u32,
            height: (dy * scale).round().max(1.0) as u32,
        }
    }

    fn pixel(&self, lat: f64, lon: f64, extent: Extent) -> (f64, f64) {
        let y = match self.projection {
            Projection::Mercator => (mercator_y(lat) - self.y0) * self.scale,
            Projection::PlateCarree => {
                (extent.north - lat) / (extent.north - extent.south) * f64::from(self.height)
            }
        };
        ((world_x(lon) - self.x0) * self.scale, y)
    }
}

/// Fills cells without blending neighbours into each other.
pub(super) fn paint_shapes(
    image: &mut RgbaImage,
    canvas: &Canvas,
    extent: Extent,
    shapes: &[Shape<'_>],
) {
    let mut points = Vec::new();
    let mut crossings = Vec::new();
    for shape in shapes {
        points.clear();
        points.extend(
            shape
                .polygon
                .iter()
                .map(|&(lat, lon)| canvas.pixel(lat, lon, extent)),
        );
        if points.len() < 3 {
            continue;
        }
        let (min, max) = points
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), &(_, y)| {
                (min.min(y), max.max(y))
            });
        let first = (min - 0.5).ceil().max(0.0) as u32;
        let last = ((max - 0.5).floor() + 1.0).clamp(0.0, f64::from(image.height())) as u32;
        for row in first..last {
            let y = f64::from(row) + 0.5;
            crossings.clear();
            let mut previous = points[points.len() - 1];
            for &current in &points {
                if (previous.1 <= y) != (current.1 <= y) {
                    let (top, bottom) = if previous.1 < current.1 {
                        (previous, current)
                    } else {
                        (current, previous)
                    };
                    let t = (y - top.1) / (bottom.1 - top.1);
                    crossings.push(top.0 + t * (bottom.0 - top.0));
                }
                previous = current;
            }
            crossings.sort_by(f64::total_cmp);
            for [from, to] in crossings.as_chunks::<2>().0 {
                let from = (from - 0.5).ceil().max(0.0) as u32;
                let to = ((to - 0.5).ceil().max(0.0) as u32).min(image.width());
                for x in from..to {
                    image.put_pixel(x, row, Rgba(shape.rgba));
                }
            }
        }
    }
}

fn blend(image: &mut RgbaImage, x: i64, y: i64, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= i64::from(image.width()) || y >= i64::from(image.height()) {
        return;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    let pixel = image.get_pixel_mut(x as u32, y as u32);
    for (channel, value) in color.into_iter().enumerate() {
        pixel[channel] =
            (f32::from(value) * alpha + f32::from(pixel[channel]) * (1.0 - alpha)).round() as u8;
    }
    pixel[3] = 255;
}

#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn overlaps(&self, other: &Rect) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

fn fill_rect(image: &mut RgbaImage, rect: Rect, color: [u8; 3], alpha: f32) {
    for y in rect.y.round() as i64..(rect.y + rect.h).round() as i64 {
        for x in rect.x.round() as i64..(rect.x + rect.w).round() as i64 {
            blend(image, x, y, color, alpha);
        }
    }
}

fn disc(image: &mut RgbaImage, (cx, cy): (f64, f64), radius: f64, color: [u8; 3]) {
    let reach = radius.ceil() as i64 + 1;
    for dy in -reach..=reach {
        for dx in -reach..=reach {
            let (x, y) = (cx.floor() as i64 + dx, cy.floor() as i64 + dy);
            let distance = (x as f64 + 0.5 - cx).hypot(y as f64 + 0.5 - cy);
            blend(image, x, y, color, (radius + 0.5 - distance) as f32);
        }
    }
}

fn line(image: &mut RgbaImage, from: (f64, f64), to: (f64, f64), radius: f64, color: [u8; 3]) {
    let steps = (from.0 - to.0).hypot(from.1 - to.1).ceil().max(1.0) as u32;
    for step in 0..=steps {
        let t = f64::from(step) / f64::from(steps);
        disc(
            image,
            (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t),
            radius,
            color,
        );
    }
}

struct Text {
    font: FontRef<'static>,
}

impl Text {
    fn new() -> Result<Self, String> {
        FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT)
            .map(|font| Self { font })
            .map_err(|error| format!("could not load the map font: {error}"))
    }

    fn width(&self, text: &str, size: f64) -> f64 {
        let font = self.font.as_scaled(size as f32);
        text.chars()
            .map(|c| f64::from(font.h_advance(font.glyph_id(c))))
            .sum()
    }

    /// `(x, y)` is the top left corner of the line.
    fn draw(
        &self,
        image: &mut RgbaImage,
        (x, y): (f64, f64),
        text: &str,
        size: f64,
        color: [u8; 3],
    ) {
        let font = self.font.as_scaled(size as f32);
        let mut pen = x as f32;
        let baseline = y as f32 + font.ascent();
        for c in text.chars() {
            let id = font.glyph_id(c);
            let glyph = id.with_scale_and_position(size as f32, point(pen, baseline));
            pen += font.h_advance(id);
            let Some(outline) = self.font.outline_glyph(glyph) else {
                continue;
            };
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, coverage| {
                // A second, offset pass thickens the light face enough to read over a map.
                for offset in 0..2 {
                    blend(
                        image,
                        bounds.min.x as i64 + i64::from(gx) + offset,
                        bounds.min.y as i64 + i64::from(gy),
                        color,
                        coverage,
                    );
                }
            });
        }
    }

    /// Text with a white outline, readable over any background.
    fn halo(&self, image: &mut RgbaImage, at: (f64, f64), text: &str, size: f64) {
        let reach = (size / 9.0).max(1.5);
        for (dx, dy) in [
            (-1.0, -1.0),
            (0.0, -1.0),
            (1.0, -1.0),
            (-1.0, 0.0),
            (1.0, 0.0),
            (-1.0, 1.0),
            (0.0, 1.0),
            (1.0, 1.0),
        ] {
            self.draw(
                image,
                (at.0 + dx * reach, at.1 + dy * reach),
                text,
                size,
                [255; 3],
            );
        }
        self.draw(image, at, text, size, INK);
    }
}

/// Draws the basemap under a Mercator canvas. Missing tiles stay blank.
fn paint_basemap(
    image: &mut RgbaImage,
    canvas: &Canvas,
    style: &MapStyle,
    notes: &mut Vec<String>,
) {
    if style.basemap == BaseMap::None {
        return;
    }
    if style.offline {
        notes.push("Offline, so the map was drawn without a basemap.".into());
        return;
    }
    let mut zoom = (canvas.scale / TILE)
        .log2()
        .ceil()
        .clamp(0.0, f64::from(style.basemap.max_zoom())) as u8;
    let range = |zoom: u8| {
        let pixels = TILE * 2f64.powi(i32::from(zoom)) / canvas.scale;
        let x0 = canvas.x0 * canvas.scale * pixels;
        let y0 = canvas.y0 * canvas.scale * pixels;
        (
            (x0 / TILE).floor() as i64,
            (y0 / TILE).floor() as i64,
            ((x0 + f64::from(canvas.width) * pixels) / TILE).floor() as i64,
            ((y0 + f64::from(canvas.height) * pixels) / TILE).floor() as i64,
        )
    };
    let count = |(left, top, right, bottom): (i64, i64, i64, i64)| {
        ((right - left + 1) * (bottom - top + 1)) as u64
    };
    while zoom > 0 && count(range(zoom)) > MAX_TILES {
        zoom -= 1;
    }
    let (left, top, right, bottom) = range(zoom);
    let wanted: Vec<(i64, i64)> = (left..=right)
        .flat_map(|x| (top..=bottom).map(move |y| (x, y)))
        .collect();
    let Ok(client) = reqwest::blocking::Client::builder()
        .user_agent(concat!(
            "RidgeCast/",
            env!("CARGO_PKG_VERSION"),
            " (coverage map export)"
        ))
        .timeout(std::time::Duration::from_secs(15))
        .build()
    else {
        notes.push("The basemap could not be requested.".into());
        return;
    };
    let basemap = style.basemap;
    // Two connections, as the OpenStreetMap tile policy asks.
    let tiles: HashMap<(i64, i64), RgbaImage> = std::thread::scope(|scope| {
        let workers: Vec<_> = wanted
            .chunks(wanted.len().div_ceil(2).max(1))
            .map(|chunk| {
                let client = client.clone();
                scope.spawn(move || {
                    let mut fetched = Vec::new();
                    let mut failures = 0;
                    for &(x, y) in chunk {
                        let url = basemap.tile_url(i32::from(zoom), x, y);
                        match fetch_tile_image(&client, &url) {
                            Some(tile) => fetched.push(((x, y), tile)),
                            None => failures += 1,
                        }
                        // A provider that is down should not cost a timeout per tile.
                        if failures >= 3 && fetched.is_empty() {
                            break;
                        }
                    }
                    fetched
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    });
    if tiles.len() < wanted.len() {
        notes.push(format!(
            "{} of {} basemap tiles could not be fetched; those areas are blank.",
            wanted.len() - tiles.len(),
            wanted.len()
        ));
    }
    composite_tiles(image, canvas, zoom, &tiles);
}

fn composite_tiles(
    image: &mut RgbaImage,
    canvas: &Canvas,
    zoom: u8,
    tiles: &HashMap<(i64, i64), RgbaImage>,
) {
    let world = TILE * 2f64.powi(i32::from(zoom));
    let ratio = world / canvas.scale;
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let wx = canvas.x0 * world + (f64::from(x) + 0.5) * ratio;
        let wy = canvas.y0 * world + (f64::from(y) + 0.5) * ratio;
        let key = ((wx / TILE).floor() as i64, (wy / TILE).floor() as i64);
        let Some(tile) = tiles.get(&key) else {
            continue;
        };
        // Bilinear within the tile; its size may differ from 256 for retina sources.
        let sample = |value: f64, side: u32| {
            let position = (value.rem_euclid(TILE) / TILE * f64::from(side) - 0.5)
                .clamp(0.0, f64::from(side - 1));
            let low = position.floor() as u32;
            (
                low,
                (low + 1).min(side - 1),
                (position - f64::from(low)) as f32,
            )
        };
        let (x0, x1, fx) = sample(wx, tile.width());
        let (y0, y1, fy) = sample(wy, tile.height());
        for channel in 0..3 {
            let at = |x, y| f32::from(tile.get_pixel(x, y)[channel]);
            let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
            let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
            pixel[channel] = (top * (1.0 - fy) + bottom * fy).round() as u8;
        }
    }
}

/// The legend as its own small picture, shared by the map and the KMZ overlay.
pub(super) fn legend_image(
    scene: &Scene<'_>,
    size: f64,
    show_site_key: bool,
) -> Result<RgbaImage, String> {
    const SHOWN: usize = 24;
    let text = Text::new()?;
    let mut rows: Vec<(Option<[u8; 3]>, String)> = scene
        .legend
        .iter()
        .take(SHOWN)
        .map(|entry| (Some(entry.rgb), clip(&entry.label, 40)))
        .collect();
    if scene.legend.len() > SHOWN {
        rows.push((None, format!("and {} more", scene.legend.len() - SHOWN)));
    }
    if show_site_key && !scene.site_legend.is_empty() {
        rows.insert(0, (None, "Combined coverage".into()));
        rows.push((None, "Individual site signal strength".into()));
        rows.extend(
            scene
                .site_legend
                .iter()
                .map(|entry| (Some(entry.rgb), entry.label.clone())),
        );
    }
    let row = size * 1.45;
    let widest = rows
        .iter()
        .map(|(_, label)| text.width(label, size))
        .fold(0.0, f64::max);
    let width = (widest + size * 2.9).ceil() as u32;
    let height = (row * rows.len().max(1) as f64 + size * 0.8).ceil() as u32;
    let mut image = RgbaImage::from_pixel(width, height, Rgba([255, 255, 255, 235]));
    for (index, (color, label)) in rows.iter().enumerate() {
        let y = size * 0.4 + row * index as f64;
        if let Some(color) = color {
            let swatch = Rect {
                x: size * 0.6,
                y: y + size * 0.2,
                w: size,
                h: size * 0.85,
            };
            fill_rect(&mut image, swatch, *color, 1.0);
        }
        text.draw(&mut image, (size * 2.1, y), label, size, INK);
    }
    Ok(image)
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit - 1).chain(['…']).collect()
    }
}

fn nice_length(maximum: f64) -> f64 {
    let magnitude = 10f64.powf(maximum.max(1.0).log10().floor());
    [5.0, 2.0, 1.0]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|&length| length <= maximum)
        .unwrap_or(magnitude)
}

fn attribution(basemap: BaseMap) -> &'static str {
    match basemap {
        BaseMap::None => "",
        BaseMap::Road => "© OpenStreetMap contributors",
        BaseMap::Topographic => "© OpenStreetMap contributors, SRTM · © OpenTopoMap (CC-BY-SA)",
        BaseMap::Satellite => "Imagery © Esri, Maxar, Earthstar Geographics",
    }
}

/// The finished map: basemap, coverage, links, sites, names, title, legend and scale.
pub(super) fn render_picture(
    scene: &Scene<'_>,
    style: &MapStyle,
    notes: &mut Vec<String>,
) -> Result<RgbaImage, String> {
    let extent = scene.extent;
    let canvas = Canvas::new(extent, style.long_side_px, Projection::Mercator);
    let (width, height) = (canvas.width.max(64), canvas.height.max(64));
    let mut image = RgbaImage::from_pixel(width, height, Rgba([242, 242, 238, 255]));
    paint_basemap(&mut image, &canvas, style, notes);

    let mut overlay = RgbaImage::new(width, height);
    paint_shapes(&mut overlay, &canvas, extent, &scene.shapes);
    for (x, y, pixel) in overlay.enumerate_pixels() {
        if pixel[3] != 0 {
            let alpha = f32::from(pixel[3]) / 255.0 * style.opacity;
            let color = [pixel[0], pixel[1], pixel[2]];
            blend(&mut image, i64::from(x), i64::from(y), color, alpha);
        }
    }
    drop(overlay);

    let text = Text::new()?;
    let unit = (f64::from(style.long_side_px) / 1600.0).max(0.75);
    let (w, h) = (f64::from(width), f64::from(height));
    let at = |lat, lon| canvas.pixel(lat, lon, extent);
    for &[a, b] in scene.links {
        line(&mut image, at(a.0, a.1), at(b.0, b.1), 2.6 * unit, [255; 3]);
        line(
            &mut image,
            at(a.0, a.1),
            at(b.0, b.1),
            1.2 * unit,
            [30, 60, 160],
        );
    }

    let margin = 14.0 * unit;
    let title_size = 30.0 * unit;
    let small = 17.0 * unit;
    let title_box = Rect {
        x: margin,
        y: margin,
        w: (text.width(&scene.title, title_size)).max(text.width(&scene.subtitle, small))
            + margin * 2.0,
        h: title_size + small + margin * 1.8,
    };
    let legend = legend_image(scene, small, false)?;
    let legend_box = Rect {
        x: margin,
        y: (h - f64::from(legend.height()) - margin).max(0.0),
        w: f64::from(legend.width()),
        h: f64::from(legend.height()),
    };

    let radius = 6.5 * unit;
    let size = 18.0 * unit;
    let mut taken = vec![title_box, legend_box];
    for site in scene.sites {
        let (x, y) = at(site.lat, site.lon);
        taken.push(Rect {
            x: x - radius,
            y: y - radius,
            w: radius * 2.0,
            h: radius * 2.0,
        });
    }
    let mut hidden = 0;
    for site in scene.sites {
        let (x, y) = at(site.lat, site.lon);
        disc(&mut image, (x, y), radius + 2.0 * unit, [255; 3]);
        disc(&mut image, (x, y), radius, INK);
        let name = clip(&site.name, 32);
        let label_width = text.width(&name, size);
        let gap = radius + 4.0 * unit;
        // Right, left, above, then below: the first spot that collides with nothing.
        let spot = [
            (x + gap, y - size * 0.6),
            (x - gap - label_width, y - size * 0.6),
            (x - label_width / 2.0, y - gap - size),
            (x - label_width / 2.0, y + gap),
        ]
        .into_iter()
        .map(|(x, y)| Rect {
            x,
            y,
            w: label_width,
            h: size,
        })
        .find(|label| {
            label.x >= 0.0
                && label.y >= 0.0
                && label.x + label.w <= w
                && label.y + label.h <= h
                && !taken.iter().any(|other| label.overlaps(other))
        });
        match spot {
            Some(label) => {
                text.halo(&mut image, (label.x, label.y), &name, size);
                taken.push(label);
            }
            None => hidden += 1,
        }
    }
    if hidden > 0 {
        notes.push(format!(
            "{hidden} site name(s) were left off the image to avoid overlapping. A larger \
             image_size makes room."
        ));
    }

    fill_rect(&mut image, title_box, [255; 3], 0.9);
    text.draw(
        &mut image,
        (margin * 2.0, margin * 1.5),
        &scene.title,
        title_size,
        INK,
    );
    text.draw(
        &mut image,
        (margin * 2.0, margin * 1.8 + title_size),
        &scene.subtitle,
        small,
        INK,
    );
    image::imageops::overlay(
        &mut image,
        &legend,
        legend_box.x as i64,
        legend_box.y as i64,
    );

    // Scale bar and credit, bottom right.
    let latitude = ((extent.north + extent.south) / 2.0).to_radians();
    let metres_per_pixel = 40_075_016.686 * latitude.cos() / canvas.scale;
    let length = nice_length(w / 5.0 * metres_per_pixel);
    let bar = length / metres_per_pixel;
    let label = if length >= 1000.0 {
        format!("{:.0} km", length / 1000.0)
    } else {
        format!("{length:.0} m")
    };
    let credit = attribution(if style.offline {
        BaseMap::None
    } else {
        style.basemap
    });
    let credit_size = 13.0 * unit;
    let mut bottom = h - margin;
    if !credit.is_empty() {
        bottom -= credit_size;
        let x = w - margin - text.width(credit, credit_size);
        text.halo(&mut image, (x, bottom), credit, credit_size);
    }
    let y = bottom - margin;
    let x = w - margin - bar;
    fill_rect(
        &mut image,
        Rect {
            x: x - 2.0,
            y: y - 2.0,
            w: bar + 4.0,
            h: 5.0 * unit + 4.0,
        },
        [255; 3],
        1.0,
    );
    fill_rect(
        &mut image,
        Rect {
            x,
            y,
            w: bar,
            h: 5.0 * unit,
        },
        INK,
        1.0,
    );
    text.halo(&mut image, (x, y - small * 1.3), &label, small);
    Ok(image)
}
