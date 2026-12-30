//! The study as one self-contained web page for people who may never have seen RidgeCast: a
//! plain-language verdict, a map for each height, and what changed between the lowest and highest,
//! outbound and optionally two-way. Switching views uses radio buttons and CSS only, so the file
//! works offline, without scripts, and from a mail attachment.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use image::ImageEncoder as _;

use super::links::{HeightLink, HeightLinks, LinkChange};
use super::trackers::{CoverageSample, PopulationTotal};
use super::{CoverageFrame, GifOptions, HEIGHT_GAIN_COLOR, HEIGHT_LOSS_COLOR, StudyAssumptions};
use crate::app::HexCell;
use crate::app::coverage_export::{ViewportGeometry, fill_polygon_rgba};
use crate::app::coverage_stats::{cell_area_km2, people};
use crate::app::units::UnitSystem;
use crate::coverage_bands::{CoverageColorScale, SignalBand, signal_band};
use crate::coverage_run::Rgba;
use crate::graph::models::NodeId;
use crate::map::tiles::BaseMap;

/// A radio marked on the page's maps, as it was when the study started.
#[derive(Clone, Debug)]
pub(super) struct Site {
    pub id: NodeId,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// What the study was run with, for the page's wording and colors.
#[derive(Clone, Copy, Debug)]
pub(super) struct ModelFacts {
    pub frequency_mhz: f64,
    pub range_m: f64,
    pub hex_resolution_m: f64,
    /// The transmitter's saved antenna height.
    pub today_m: f64,
    /// Heights are above the surface (roof, canopy) rather than bare ground.
    pub above_surface: bool,
    pub colors: CoverageColorScale,
}

pub(super) struct Page<'a> {
    pub geometry: ViewportGeometry,
    pub options: GifOptions,
    /// Outbound coverage, lowest height first; at least two.
    pub frames: &'a [CoverageFrame],
    /// Cells served both ways: empty when not computed, otherwise one frame per height.
    pub two_way_frames: &'a [CoverageFrame],
    /// One per frame.
    pub samples: &'a [CoverageSample],
    /// Empty when links were not solved, otherwise one per frame.
    pub link_frames: &'a [HeightLinks],
    pub show_links: bool,
    pub transmitter: NodeId,
    /// The transmitter and, when chosen, the other radios to name.
    pub sites: &'a [Site],
    pub positions: &'a HashMap<NodeId, (f64, f64)>,
    pub assumptions: &'a StudyAssumptions,
    pub model: ModelFacts,
    pub notes: &'a [String],
    /// The planner's own words for the reader; may be empty.
    pub intro: &'a str,
    /// RGBA pixels of the basemap, or `None` for a plain white map.
    pub basemap: Option<&'a [u8]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Outbound,
    TwoWay,
}

impl Direction {
    /// Distinguishes this direction's element ids.
    fn id(self) -> char {
        match self {
            Self::Outbound => 'o',
            Self::TwoWay => 't',
        }
    }
}

/// One direction's covered ground at every height, and what changed along the way.
struct Ground<'a> {
    direction: Direction,
    cells: Vec<Vec<&'a HexCell>>,
    areas: Vec<f64>,
    /// `steps[i]` is from height `i` to `i + 1`.
    steps: Vec<Change<'a>>,
    /// Lowest to highest.
    overall: Change<'a>,
}

impl<'a> Ground<'a> {
    fn new(direction: Direction, cells: Vec<Vec<&'a HexCell>>) -> Self {
        let areas = cells.iter().map(|cells| area_of(cells)).collect();
        let steps = cells
            .windows(2)
            .map(|pair| Change::between(&pair[0], &pair[1]))
            .collect();
        let overall = Change::between(&cells[0], &cells[cells.len() - 1]);
        Self {
            direction,
            cells,
            areas,
            steps,
            overall,
        }
    }
}

const STYLE: &str = "\
body{margin:0;background:#0a141e;color:#f8f7f0;font:17px/1.5 'Segoe UI',system-ui,sans-serif}\
main{max-width:1500px;margin:auto;padding:1.35rem}\
header{color:#ffb061;font-weight:600;letter-spacing:.12em;font-size:14px}\
h1{font:normal clamp(28px,4vw,45px) Georgia,serif;margin:.4em 0 .15em}\
p{margin:.5em 0 .9em}\
fieldset{padding:0;border:0;margin:0;min-width:0}\
legend{margin-bottom:.4em;padding:0;color:#b3c3cf}\
input{position:absolute;opacity:0;pointer-events:none}\
label{display:inline-block;border:1px solid #51677b;cursor:pointer;padding:.38em .72em;\
margin:.17em .31em .17em 0;border-radius:.3em}\
label:hover{border-color:#50c8ff}\
input:checked+label{background:#50c8ff;color:#0a141e;border-color:#50c8ff}\
input:focus-visible+label{outline:3px solid #ffb061}\
.row{height:.4em}\
.take{font-size:1.2em;color:#ffb061;margin:.5em 0}\
.view{display:none;margin:12px 0;gap:1.2rem;grid-template-columns:minmax(0,3fr) minmax(16rem,1fr)}\
@media(max-width:800px){.view{grid-template-columns:minmax(0,1fr)}}\
.map{display:block;height:auto;margin:auto;background-color:#fff;background-size:100% 100%}\
.name{fill:#0a141e;stroke:#fff;paint-order:stroke;font-weight:600}\
.big{font-size:clamp(30px,3.6vw,52px);font-weight:600;color:#ffb061;line-height:1.15}\
dl{margin:.8em 0}dt{color:#b3c3cf}dd{margin:0 0 .7em;font-size:1.5em;font-weight:600}\
dd small{display:block;font-size:.6em;font-weight:400;color:#b3c3cf}\
.gain{color:#00cd64}.loss{color:#ff6b6b}\
.key{display:flex;flex-wrap:wrap;justify-content:center;align-items:center;gap:.3em 1.1em;\
color:#b3c3cf;font-size:15px;margin-top:.4em}\
.key i{display:inline-block;width:.8em;height:.8em;margin-right:.35em}\
.key .ramp{width:9em;margin:0 .5em}\
.chart{width:100%;height:auto;background:#111f2c;border-radius:.3em}\
.chart text{fill:#b3c3cf;font-size:12px}\
.scroll{overflow-x:auto}table{border-collapse:collapse;margin:1em 0}\
th,td{padding:.3em .9em;border-bottom:1px solid #27394a;text-align:right;white-space:nowrap}\
th:first-child,td:first-child{position:sticky;left:0;background:#0a141e}\
details{margin:1em 0;color:#b3c3cf}summary{cursor:pointer;color:#50c8ff}\
a{color:#50c8ff}footer{color:#b3c3cf;font-size:15px}";

/// Coverage cells are translucent over a basemap so the ground stays readable.
const BASEMAP_CELL_OPACITY: f32 = 0.75;
/// Covered ground that hears the transmitter but cannot answer it.
const NO_REPLY_COLOR: Rgba = (70, 130, 220, 255);
/// Ground that could not be evaluated.
const UNKNOWN_COLOR: Rgba = (115, 115, 125, 255);
/// Ground covered at both ends of a comparison.
const KEPT_COLOR: Rgba = (198, 207, 216, 255);
const OUTBOUND_LINE: &str = "#00cd64";
const TWO_WAY_LINE: &str = "#50c8ff";
/// This few changed cells, drawn smaller than a map label, are hard to find, so each is circled.
const RING_AT_MOST: usize = 6;
const BASEMAP_JPEG_QUALITY: u8 = 80;

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn check(cancel: &AtomicU64) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) == 1 {
        Ok(())
    } else {
        Err("Web page export canceled.".to_string())
    }
}

/// Folded from 0.0: an empty float `sum` is -0.0, which would print a minus sign.
fn area_of(cells: &[&HexCell]) -> f64 {
    cells
        .iter()
        .fold(0.0, |total, cell| total + cell_area_km2(cell))
}

fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn png_data_uri(pixels: &[u8], geometry: ViewportGeometry) -> Result<String, String> {
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            pixels,
            geometry.width,
            geometry.height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|error| format!("Could not encode a map image: {error}"))?;
    Ok(data_uri("image/png", &png))
}

/// Basemaps are photographic, so JPEG keeps the file small enough to send.
fn jpeg_data_uri(pixels: &[u8], geometry: ViewportGeometry) -> Result<String, String> {
    let rgb: Vec<u8> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, BASEMAP_JPEG_QUALITY)
        .write_image(
            &rgb,
            geometry.width,
            geometry.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|error| format!("Could not encode the basemap: {error}"))?;
    Ok(data_uri("image/jpeg", &jpeg))
}

/// The cells alone on a transparent canvas; later cells paint over earlier ones.
fn cell_layer<'a>(
    geometry: ViewportGeometry,
    cells: impl Iterator<Item = (&'a HexCell, Rgba)>,
    cancel: &AtomicU64,
) -> Result<String, String> {
    let (width, height) = (geometry.width as usize, geometry.height as usize);
    let mut pixels = vec![0; width * height * 4];
    let mut projected = Vec::with_capacity(8);
    for (cell, color) in cells {
        check(cancel)?;
        if color.3 == 0 {
            continue;
        }
        projected.clear();
        projected.extend(
            cell.polygon
                .iter()
                .map(|&(lat, lon)| geometry.to_pixel(lon, lat)),
        );
        // Opaque here; the page sets one opacity for the whole layer.
        fill_polygon_rgba(
            &mut pixels,
            width,
            height,
            &projected,
            (color.0, color.1, color.2, 255),
        );
    }
    png_data_uri(&pixels, geometry)
}

fn css_color((r, g, b, _): Rgba) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// `+2%`, `−3%` or `+<1%`; nothing to compare with when `base` is zero.
fn percent(change: f64, base: f64) -> Option<String> {
    if base <= 0.0 {
        return None;
    }
    let share = 100.0 * change / base;
    let sign = if share < 0.0 { "−" } else { "+" };
    Some(if share != 0.0 && share.abs() < 1.0 {
        format!("{sign}<1%")
    } else {
        format!("{sign}{:.0}%", share.abs())
    })
}

struct MapLink {
    from: NodeId,
    to: NodeId,
    color: String,
}

impl Page<'_> {
    fn units(&self) -> UnitSystem {
        self.options.units
    }

    fn area_unit_text(&self) -> &'static str {
        match self.units() {
            UnitSystem::Metric => "km²",
            UnitSystem::UsCustomary => "mi²",
        }
    }

    fn area(&self, square_kilometers: f64) -> String {
        format!(
            "{:.2} {}",
            self.units().area_unit(square_kilometers),
            self.area_unit_text()
        )
    }

    /// `+1.20 km²`, `−0.30 km²` or `No change`.
    fn signed_area(&self, square_kilometers: f64) -> String {
        if square_kilometers.abs() < 1e-9 {
            return "No change".to_string();
        }
        let sign = if square_kilometers < 0.0 { "−" } else { "+" };
        format!("{sign}{}", self.area(square_kilometers.abs()))
    }

    /// [`signed_area`](Self::signed_area) with its share of `base`.
    fn change_text(&self, change: f64, base: f64) -> String {
        let text = self.signed_area(change);
        match percent(change, base) {
            Some(share) if change.abs() >= 1e-9 => format!("{text} ({share})"),
            _ => text,
        }
    }

    fn height(&self, meters: f64) -> String {
        let value = format!("{:.1}", self.units().height_unit(meters));
        let value = value.strip_suffix(".0").unwrap_or(&value);
        format!("{value} {}", self.units().short_unit())
    }

    fn height_at(&self, index: usize) -> String {
        self.height(self.samples[index].height_m)
    }

    /// Whether height `index` is the antenna's saved height.
    fn is_today(&self, index: usize) -> bool {
        (self.samples[index].height_m - self.model.today_m).abs() < 0.05
    }

    fn above(&self) -> &'static str {
        if self.model.above_surface {
            "above the surface (roof or treetops)"
        } else {
            "above ground"
        }
    }

    fn name(&self) -> &str {
        self.sites
            .iter()
            .find(|site| site.id == self.transmitter)
            .map_or("this radio", |site| site.name.as_str())
    }

    fn direction_label(direction: Direction) -> &'static str {
        match direction {
            Direction::Outbound => "Can hear it",
            Direction::TwoWay => "Two-way",
        }
    }

    /// Color of a link, matching the coverage bands.
    fn band_color(&self, snr_db: f64) -> String {
        let [r, g, b, _] = super::GIF_BAND_COLORS[match signal_band(
            snr_db,
            self.options.snr_good,
            self.options.snr_fair,
            self.options.snr_marginal,
        ) {
            SignalBand::Good => 0,
            SignalBand::Fair => 1,
            SignalBand::Marginal => 2,
            SignalBand::Poor => 3,
        }];
        css_color((r, g, b, 255))
    }

    /// What the map's cell colors mean: a ramp when the map blends them, swatches otherwise.
    /// Only values at or above the study's threshold appear.
    fn signal_key(&self) -> String {
        let colors = self.model.colors;
        let threshold = self.assumptions.threshold_db;
        if colors.smooth && colors.good > threshold {
            const STOPS: u32 = 16;
            let stops: Vec<_> = (0..=STOPS)
                .map(|stop| {
                    let value =
                        threshold + (colors.good - threshold) * f64::from(stop) / f64::from(STOPS);
                    css_color(colors.color_rgba(value, 255))
                })
                .collect();
            return format!(
                "<span>Weakest counted ({threshold:.0} dB)\
                 <i class=\"ramp\" style=\"background:linear-gradient(90deg,{})\"></i>\
                 Strong ({:.0} dB or more)</span>",
                stops.join(","),
                colors.good
            );
        }
        let (good, fair, marginal) = (colors.good, colors.fair, colors.marginal);
        let weakest = if threshold > marginal {
            format!("Weak (≥ {threshold:.0} dB)")
        } else {
            format!("Weak (> {marginal:.0} dB)")
        };
        let bands = [
            (f64::INFINITY, format!("Strong (≥ {good:.0} dB)")),
            (good, format!("Good (≥ {:.0} dB)", fair.max(threshold))),
            (fair, weakest),
            (marginal, format!("Very weak (≤ {marginal:.0} dB)")),
        ];
        bands
            .into_iter()
            .zip(super::GIF_BAND_COLORS)
            .filter(|((below, _), _)| threshold < *below)
            .map(|((_, label), [r, g, b, _])| swatch(&css_color((r, g, b, 255)), &label))
            .collect()
    }

    fn links_solved(&self) -> bool {
        !self.link_frames.is_empty()
    }

    /// The radios the transmitter links with in this direction at one height.
    fn links_at(&self, index: usize, direction: Direction) -> Vec<HeightLink> {
        let Some(frame) = self.link_frames.get(index) else {
            return Vec::new();
        };
        let outbound = frame
            .links
            .iter()
            .filter(|link| link.source == self.transmitter);
        match direction {
            Direction::Outbound => outbound.copied().collect(),
            // One line per radio that works both ways, at the weaker direction's SNR.
            Direction::TwoWay => outbound
                .filter_map(|out| {
                    let back = frame.links.iter().find(|link| {
                        link.source == out.target && link.target == self.transmitter
                    })?;
                    Some(HeightLink {
                        snr_db: out.snr_db.min(back.snr_db),
                        ..*out
                    })
                })
                .collect(),
        }
    }

    /// One map: the cell layer, links, circles around `ringed` cells, then radios.
    fn map(&self, layer: &str, links: &[MapLink], ringed: &[&HexCell], alt: &str) -> String {
        let geometry = self.geometry;
        let (width, height) = (geometry.width, geometry.height);
        let font = font_size(width);
        let pixel = |id: &NodeId| {
            self.positions
                .get(id)
                .map(|&(lat, lon)| geometry.to_pixel(lon, lat))
        };
        let opacity = if self.basemap.is_some() {
            BASEMAP_CELL_OPACITY
        } else {
            1.0
        };
        let mut svg = format!(
            "<svg class=\"map\" viewBox=\"0 0 {width} {height}\" role=\"img\" \
             aria-label=\"{}\"><image href=\"{layer}\" width=\"{width}\" height=\"{height}\" \
             opacity=\"{opacity}\"/>",
            escape(alt)
        );
        // A dark casing keeps a link visible over coverage of its own color.
        for link in links {
            if let (Some(from), Some(to)) = (pixel(&link.from), pixel(&link.to)) {
                for (color, stroke) in [("#0a141e", 5.0), (link.color.as_str(), 2.5)] {
                    let _ = write!(
                        svg,
                        "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" \
                         stroke=\"{color}\" stroke-width=\"{stroke}\"/>",
                        from.0, from.1, to.0, to.1
                    );
                }
            }
        }
        for cell in ringed {
            let (lat, lon) = cell.center();
            let (x, y) = geometry.to_pixel(lon, lat);
            for (color, stroke) in [("#fff", 5.0), ("#0a141e", 2.0)] {
                let _ = write!(
                    svg,
                    "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"{font:.1}\" fill=\"none\" \
                     stroke=\"{color}\" stroke-width=\"{stroke}\"/>"
                );
            }
        }
        // The transmitter is drawn last, and a radio on top of it is named below instead.
        let transmitter = pixel(&self.transmitter);
        let mut sites: Vec<_> = self.sites.iter().collect();
        sites.sort_by_key(|site| site.id == self.transmitter);
        for site in sites {
            let (x, y) = geometry.to_pixel(site.lon, site.lat);
            if !(0.0..=width as f32).contains(&x) || !(0.0..=height as f32).contains(&y) {
                continue;
            }
            let studied = site.id == self.transmitter;
            let (radius, fill) = if studied {
                (font * 0.55, "#50c8ff")
            } else {
                (font * 0.4, "#fff")
            };
            let below = !studied
                && transmitter
                    .is_some_and(|(tx, ty)| (tx - x).abs() < font * 4.0 && (ty - y).abs() < font);
            let label_y = if below {
                y + radius + font
            } else {
                y - radius - font * 0.35
            };
            let _ = write!(
                svg,
                "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"{radius:.1}\" fill=\"{fill}\" \
                 stroke=\"#0a141e\" stroke-width=\"3\"/><text class=\"name\" x=\"{x:.1}\" \
                 y=\"{label_y:.1}\" text-anchor=\"middle\" font-size=\"{font:.1}\" \
                 stroke-width=\"{:.1}\">{}</text>",
                font * 0.25,
                escape(&site.name)
            );
        }
        self.scale_bar(&mut svg, font);
        svg.push_str("</svg>");
        svg
    }

    /// A north-up scale bar in the bottom-left corner.
    fn scale_bar(&self, svg: &mut String, font: f32) {
        let width = f64::from(self.geometry.width);
        let height = f64::from(self.geometry.height);
        let (_, latitude) = self.geometry.to_lon_lat(width / 2.0, height / 2.0);
        let meters_per_pixel =
            40_075_016.686 * latitude.to_radians().cos() / self.geometry.world_size;
        // Work in the displayed unit so the bar reads as a round number of it.
        let feet = self.units().prefers_feet();
        let meters_per_unit = if feet { 0.3048 } else { 1.0 };
        let wanted = meters_per_pixel * width / 5.0 / meters_per_unit;
        let long_unit = if feet { 5_280.0 } else { 1_000.0 };
        let (scale, unit) = if wanted >= long_unit {
            (long_unit, self.units().long_unit())
        } else {
            (1.0, self.units().short_unit())
        };
        let length = round_down(wanted / scale);
        let pixels = length * scale * meters_per_unit / meters_per_pixel;
        if !(pixels.is_finite() && pixels > 0.0) {
            return;
        }
        let (x, y) = (f64::from(font), height - f64::from(font));
        let _ = write!(
            svg,
            "<path d=\"M{x:.1} {y:.1}h{pixels:.1}\" stroke=\"#0a141e\" stroke-width=\"4\"/>\
             <text class=\"name\" x=\"{x:.1}\" y=\"{:.1}\" font-size=\"{font:.1}\" \
             stroke-width=\"{:.1}\">{length} {unit} · north up</text>",
            y - f64::from(font) * 0.5,
            font * 0.25
        );
    }

    /// Covered area by height for every direction, with today's height and the viewed points.
    fn chart(&self, grounds: &[Ground<'_>], viewed: Direction, current: &[usize]) -> String {
        const WIDTH: f64 = 360.0;
        const HEIGHT: f64 = 230.0;
        const LEFT: f64 = 52.0;
        const RIGHT: f64 = 14.0;
        const TOP: f64 = 38.0;
        const BOTTOM: f64 = 34.0;
        let heights: Vec<f64> = self
            .samples
            .iter()
            .map(|sample| self.units().height_unit(sample.height_m))
            .collect();
        let (Some(&low), Some(&high)) = (heights.first(), heights.last()) else {
            return String::new();
        };
        let largest = grounds
            .iter()
            .flat_map(|ground| &ground.areas)
            .map(|&area| self.units().area_unit(area))
            .fold(0.0, f64::max);
        let tick = tick_step(largest);
        let top = tick * 4.0;
        let x = |value: f64| {
            LEFT + (value - low) / (high - low).max(f64::EPSILON) * (WIDTH - LEFT - RIGHT)
        };
        let y = |value: f64| HEIGHT - BOTTOM - value / top * (HEIGHT - TOP - BOTTOM);
        let mut svg = format!(
            "<svg class=\"chart\" viewBox=\"0 0 {WIDTH} {HEIGHT}\" role=\"img\" \
             aria-label=\"Covered area by antenna height\">\
             <text x=\"8\" y=\"16\">Covered area ({})</text>\
             <text x=\"{}\" y=\"{}\" text-anchor=\"middle\">Antenna height ({})</text>",
            self.area_unit_text(),
            (LEFT + WIDTH - RIGHT) / 2.0,
            HEIGHT - 4.0,
            self.units().short_unit()
        );
        if grounds.len() > 1 {
            let _ = write!(
                svg,
                "<text x=\"210\" y=\"16\" style=\"fill:{OUTBOUND_LINE}\">{}</text>\
                 <text x=\"298\" y=\"16\" style=\"fill:{TWO_WAY_LINE}\">{}</text>",
                Self::direction_label(Direction::Outbound),
                Self::direction_label(Direction::TwoWay)
            );
        }
        for step in 0..=4 {
            let value = tick * f64::from(step);
            let _ = write!(
                svg,
                "<path d=\"M{LEFT} {0:.1}H{1}\" stroke=\"#27394a\"/>\
                 <text x=\"{2}\" y=\"{3:.1}\" text-anchor=\"end\">{4}</text>",
                y(value),
                WIDTH - RIGHT,
                LEFT - 6.0,
                y(value) + 4.0,
                short_number(value, tick)
            );
        }
        let today = self.units().height_unit(self.model.today_m);
        if (low..=high).contains(&today) {
            let _ = write!(
                svg,
                "<path d=\"M{0:.1} {TOP}V{1}\" stroke=\"#ffb061\" stroke-dasharray=\"4 3\"/>\
                 <text x=\"{0:.1}\" y=\"{2}\" text-anchor=\"middle\">today</text>",
                x(today),
                HEIGHT - BOTTOM,
                TOP - 6.0
            );
        }
        for ground in grounds {
            let color = match ground.direction {
                Direction::Outbound => OUTBOUND_LINE,
                Direction::TwoWay => TWO_WAY_LINE,
            };
            let points: Vec<(f64, f64)> = heights
                .iter()
                .zip(&ground.areas)
                .map(|(&height, &area)| (x(height), y(self.units().area_unit(area))))
                .collect();
            let line: Vec<String> = points
                .iter()
                .map(|(x, y)| format!("{x:.1},{y:.1}"))
                .collect();
            let _ = write!(
                svg,
                "<polyline points=\"{}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\"/>",
                line.join(" ")
            );
            for (index, (px, py)) in points.iter().enumerate() {
                let _ = write!(
                    svg,
                    "<circle cx=\"{px:.1}\" cy=\"{py:.1}\" r=\"3\" fill=\"{color}\"/>"
                );
                if ground.direction == viewed && current.contains(&index) {
                    let _ = write!(
                        svg,
                        "<circle cx=\"{px:.1}\" cy=\"{py:.1}\" r=\"8\" fill=\"none\" \
                         stroke=\"#ffb061\" stroke-width=\"3\"/>"
                    );
                }
            }
        }
        // Label every height while they fit; counting from the top always names the highest.
        let every = heights.len().div_ceil(8).max(1);
        for (index, &height) in heights.iter().enumerate() {
            if (heights.len() - 1 - index).is_multiple_of(every) {
                let text = format!("{height:.1}");
                let _ = write!(
                    svg,
                    "<text x=\"{:.1}\" y=\"{}\" text-anchor=\"middle\">{}</text>",
                    x(height),
                    HEIGHT - BOTTOM + 14.0,
                    text.strip_suffix(".0").unwrap_or(&text)
                );
            }
        }
        svg.push_str("</svg>");
        svg
    }

    /// The page's verdict for one direction, in words a non-specialist can act on.
    fn takeaway(&self, ground: &Ground<'_>, grounds: &[Ground<'_>]) -> String {
        let outbound = &grounds[0];
        let areas = &ground.areas;
        let last = areas.len() - 1;
        let (low, high) = (self.height_at(0), self.height_at(last));
        let base = areas[0];
        let total = areas[last] - base;
        let share = percent(total, base).map_or_else(String::new, |share| format!(" ({share})"));
        let flat = areas.iter().all(|&area| (area - base).abs() < 1e-9);
        let mut text = if flat {
            format!("Height makes no difference to covered area from {low} to {high}.")
        } else if total.abs() < 1e-9 {
            format!("Covered area is the same at {low} and {high}, though it differs in between.")
        } else if total < 0.0 {
            format!(
                "Going higher does not add covered area overall: {} from {low} to {high}.",
                self.change_text(total, base)
            )
        } else if base > 0.0 && total < base * 0.05 {
            format!(
                "Height barely matters{}: going from {low} to {high} adds only {}{share}.",
                match ground.direction {
                    Direction::Outbound if grounds.len() > 1 => " for hearing it",
                    Direction::Outbound => " here",
                    Direction::TwoWay => " for two-way",
                },
                self.area(total)
            )
        } else {
            let mut text = format!(
                "Going from {low} to {high} adds {}{share}.",
                self.area(total)
            );
            if last > 1 {
                let (step, gain) = areas
                    .windows(2)
                    .map(|pair| pair[1] - pair[0])
                    .enumerate()
                    .fold(
                        (0, f64::MIN),
                        |best, next| {
                            if next.1 > best.1 { next } else { best }
                        },
                    );
                let _ = write!(
                    text,
                    " The biggest step is {} → {} (+{}).",
                    self.height_at(step),
                    self.height_at(step + 1),
                    self.area(gain)
                );
                if let Some(enough) = areas
                    .iter()
                    .position(|&area| area - base >= total * 0.9)
                    .filter(|&index| index < last)
                {
                    let _ = write!(
                        text,
                        " Most of the gain (90%) is in place by {}.",
                        self.height_at(enough)
                    );
                }
            }
            text
        };
        // The page opens on hearing, so say there if talking back gains far more.
        if ground.direction == Direction::Outbound
            && let Some(two_way) = grounds.get(1)
            && two_way.areas[0] > 0.0
        {
            let grows = (two_way.areas[last] - two_way.areas[0]) / two_way.areas[0];
            let hears = if base > 0.0 { total / base } else { 0.0 };
            if grows >= 0.05 && grows > hears * 2.0 {
                let _ = write!(
                    text,
                    " It matters more for talking back: two-way area grows by {:.0}%.",
                    grows * 100.0
                );
            }
        }
        if ground.direction == Direction::TwoWay && outbound.areas[last] > 0.0 {
            // Rounded down, so "all" is never claimed for ground that only nearly all answers.
            let replies = (100.0 * areas[last] / outbound.areas[last] + 1e-9).floor();
            let amount = if ground.cells[last].len() == outbound.cells[last].len() {
                "all".to_string()
            } else if replies >= 98.0 {
                "almost all".to_string()
            } else {
                format!("{replies:.0}%")
            };
            let _ = write!(
                text,
                " At {high}, two-way works on {amount} of the ground that can hear it."
            );
        }
        text
    }

    fn population_text(total: Option<PopulationTotal>) -> String {
        match total {
            Some(total) if total.partial => format!("{} (partial)", people(total.people)),
            Some(total) => people(total.people),
            None => "Unavailable".to_string(),
        }
    }

    fn population(&self, index: usize, direction: Direction) -> Option<PopulationTotal> {
        let sample = &self.samples[index];
        match direction {
            Direction::Outbound => sample.population,
            Direction::TwoWay => sample.two_way.and_then(|total| total.population),
        }
    }

    fn any_population(&self) -> bool {
        self.samples
            .iter()
            .any(|sample| sample.population.is_some())
    }

    fn height_view(
        &self,
        index: usize,
        ground: &Ground<'_>,
        grounds: &[Ground<'_>],
        unknown: &[&HexCell],
        cancel: &AtomicU64,
    ) -> Result<String, String> {
        let direction = ground.direction;
        // Unknown ground, then (two-way) ground that only listens, then covered ground.
        let listeners: &[&HexCell] = match direction {
            Direction::Outbound => &[],
            Direction::TwoWay => &grounds[0].cells[index],
        };
        let layer = cell_layer(
            self.geometry,
            unknown
                .iter()
                .map(|cell| (*cell, UNKNOWN_COLOR))
                .chain(listeners.iter().map(|cell| (*cell, NO_REPLY_COLOR)))
                .chain(
                    ground.cells[index]
                        .iter()
                        .map(|cell| (*cell, cell.color_rgba)),
                ),
            cancel,
        )?;
        let reached = self.links_at(index, direction);
        let links: Vec<_> = reached
            .iter()
            .filter(|_| self.show_links)
            .map(|link| MapLink {
                from: link.source,
                to: link.target,
                color: self.band_color(link.snr_db),
            })
            .collect();
        let area = ground.areas[index];
        let title = match direction {
            Direction::Outbound => "Area that can hear it",
            Direction::TwoWay => "Two-way area",
        };
        let summary = format!(
            "Map, {} at {}: {}.",
            Self::direction_label(direction),
            self.height_at(index),
            self.area(area)
        );
        let today = if self.is_today(index) {
            " <small>today</small>"
        } else {
            ""
        };
        let mut side = format!(
            "<div class=\"big\">{}{today}</div><dl><dt>{title}</dt><dd>{}</dd>",
            self.height_at(index),
            self.area(area)
        );
        if let Some(step) = index.checked_sub(1) {
            let before = ground.areas[step];
            let _ = write!(
                side,
                "<dt>Compared with {}</dt><dd>{}</dd>",
                self.height_at(step),
                self.change_text(area - before, before)
            );
        }
        if self.any_population() {
            let who = match direction {
                Direction::Outbound => "People who can hear it",
                Direction::TwoWay => "People with two-way",
            };
            let _ = write!(
                side,
                "<dt>{who}</dt><dd>{}</dd>",
                Self::population_text(self.population(index, direction))
            );
        }
        if self.links_solved() {
            let who = match direction {
                Direction::Outbound => "Other radios that hear it",
                Direction::TwoWay => "Radios it can talk with",
            };
            let _ = write!(side, "<dt>{who}</dt><dd>{}</dd>", reached.len());
        }
        let _ = write!(side, "</dl>{}", self.chart(grounds, direction, &[index]));
        let mut legend = self.signal_key();
        if direction == Direction::TwoWay {
            legend.push_str(&swatch(
                &css_color(NO_REPLY_COLOR),
                &format!("Can hear {0}, but {0} cannot hear you", self.name()),
            ));
        }
        if !unknown.is_empty() {
            legend.push_str(&swatch(
                &css_color(UNKNOWN_COLOR),
                "No terrain data, not counted",
            ));
        }
        if !links.is_empty() {
            legend.push_str("<span>Lines: links to other radios, colored the same way</span>");
        }
        Ok(format!(
            "<section class=\"view\" id=\"p{}{index}\"><div>{}<div class=\"key\">{legend}</div></div>\
             <aside>{side}</aside></section>",
            direction.id(),
            self.map(&layer, &links, &[], &summary)
        ))
    }

    fn change_view(
        &self,
        ground: &Ground<'_>,
        grounds: &[Ground<'_>],
        unknown: &[&HexCell],
        cancel: &AtomicU64,
    ) -> Result<String, String> {
        let direction = ground.direction;
        let last = self.samples.len() - 1;
        let change = &ground.overall;
        // Unchanged ground is drawn faintly so the changes can be placed.
        let gained: HashSet<_> = change
            .gained
            .iter()
            .filter_map(|cell| super::cell_key(cell))
            .collect();
        let kept = ground.cells[last]
            .iter()
            .filter(|cell| super::cell_key(cell).is_some_and(|key| !gained.contains(&key)));
        let layer = cell_layer(
            self.geometry,
            unknown
                .iter()
                .map(|cell| (*cell, UNKNOWN_COLOR))
                .chain(kept.map(|cell| (*cell, KEPT_COLOR)))
                .chain(change.gained.iter().map(|cell| (*cell, HEIGHT_GAIN_COLOR)))
                .chain(change.lost.iter().map(|cell| (*cell, HEIGHT_LOSS_COLOR))),
            cancel,
        )?;
        let frame_of = |index| HeightLinks {
            links: self.links_at(index, direction),
            ..Default::default()
        };
        let links: Vec<_> = if self.show_links {
            super::links::compare(
                self.transmitter,
                &frame_of(0),
                &frame_of(last),
                self.positions,
            )
            .links
            .into_iter()
            .map(|link| MapLink {
                from: link.source,
                to: link.target,
                color: match link.change {
                    LinkChange::Kept => "#8a9aa8".to_string(),
                    LinkChange::Lost => css_color(HEIGHT_LOSS_COLOR),
                    LinkChange::Gained => css_color(HEIGHT_GAIN_COLOR),
                },
            })
            .collect()
        } else {
            Vec::new()
        };
        let changed: Vec<&HexCell> = change.gained.iter().chain(&change.lost).copied().collect();
        let small = changed.first().is_some_and(|cell| {
            let (lat, lon) = cell.center();
            let (cx, cy) = self.geometry.to_pixel(lon, lat);
            cell.polygon.first().is_some_and(|&(lat, lon)| {
                let (x, y) = self.geometry.to_pixel(lon, lat);
                (x - cx).hypot(y - cy) < font_size(self.geometry.width) * 0.5
            })
        });
        let ringed: &[&HexCell] = if small && changed.len() <= RING_AT_MOST {
            &changed
        } else {
            &[]
        };
        let base = ground.areas[0];
        let net = ground.areas[last] - base;
        let summary = format!(
            "Map, {} changes from {} to {}: {}.",
            Self::direction_label(direction),
            self.height_at(0),
            self.height_at(last),
            self.change_text(net, base)
        );
        let part = |class: &str, sign: &str, cells: &[&HexCell]| {
            if cells.is_empty() {
                "<dd>None</dd>".to_string()
            } else {
                format!(
                    "<dd class=\"{class}\">{sign}{}</dd>",
                    self.area(area_of(cells))
                )
            }
        };
        let mut side = format!(
            "<div class=\"big\">{} → {}</div><dl><dt>Net change</dt><dd>{}</dd>\
             <dt>Gained</dt>{}<dt>Lost</dt>{}",
            self.height_at(0),
            self.height_at(last),
            self.change_text(net, base),
            part("gain", "+", &change.gained),
            part("loss", "−", &change.lost)
        );
        if let (Some(a), Some(b)) = (
            self.population(0, direction),
            self.population(last, direction),
        ) {
            let difference = b.people.round() - a.people.round();
            let sign = if difference < 0.0 { "−" } else { "+" };
            let partial = if a.partial || b.partial {
                " (partial)"
            } else {
                ""
            };
            let _ = write!(
                side,
                "<dt>People, net change</dt><dd>{sign}{}{partial}</dd>",
                people(difference.abs())
            );
        }
        if self.links_solved() {
            let _ = write!(
                side,
                "<dt>Radios linked</dt><dd>{} → {}</dd>",
                self.links_at(0, direction).len(),
                self.links_at(last, direction).len()
            );
        }
        let _ = write!(side, "</dl>{}", self.chart(grounds, direction, &[0, last]));
        let mut legend = [
            (HEIGHT_GAIN_COLOR, "Gained"),
            (HEIGHT_LOSS_COLOR, "Lost"),
            (KEPT_COLOR, "Covered at both heights"),
        ]
        .map(|(color, label)| swatch(&css_color(color), label))
        .concat();
        if !unknown.is_empty() {
            legend.push_str(&swatch(
                &css_color(UNKNOWN_COLOR),
                "No terrain data, not counted",
            ));
        }
        if !links.is_empty() {
            legend.push_str("<span>Lines: green new, red lost, gray unchanged</span>");
        }
        Ok(format!(
            "<section class=\"view\" id=\"p{}c\"><div>{}<div class=\"key\">{legend}</div></div>\
             <aside>{side}</aside></section>",
            direction.id(),
            self.map(&layer, &links, ringed, &summary)
        ))
    }

    /// The numbers behind every view: a readable table, and everything as a CSV download.
    fn table(&self, grounds: &[Ground<'_>]) -> String {
        let population = self.any_population();
        let links = self.links_solved();
        let area_unit = match self.units() {
            UnitSystem::Metric => "km2",
            UnitSystem::UsCustomary => "mi2",
        };
        let mut headings = vec![format!("height_{}", self.units().short_unit())];
        let mut titles = vec!["Height"];
        for ground in grounds {
            let prefix = match ground.direction {
                Direction::Outbound => "",
                Direction::TwoWay => "two_way_",
            };
            for heading in ["covered_cells", "area", "gained_cells", "lost_cells"] {
                headings.push(if heading == "area" {
                    format!("{prefix}area_{area_unit}")
                } else {
                    format!("{prefix}{heading}")
                });
            }
            titles.extend(["Area", "Change"]);
            if population {
                headings.push(format!("{prefix}population"));
                headings.push(format!("{prefix}population_partial"));
                titles.push("People");
            }
            if links {
                headings.push(format!("{prefix}linked_radios"));
                titles.push("Radios");
            }
        }
        let mut csv = headings.join(",") + "\n";
        let mut html = "<div class=\"scroll\"><table><thead>".to_string();
        if grounds.len() > 1 {
            let span = 2 + usize::from(population) + usize::from(links);
            html.push_str("<tr><th></th>");
            for ground in grounds {
                let _ = write!(
                    html,
                    "<th colspan=\"{span}\" scope=\"colgroup\">{}</th>",
                    Self::direction_label(ground.direction)
                );
            }
            html.push_str("</tr>");
        }
        html.push_str("<tr>");
        for title in titles {
            let _ = write!(html, "<th scope=\"col\">{title}</th>");
        }
        html.push_str("</tr></thead><tbody>");
        for (index, sample) in self.samples.iter().enumerate() {
            let today = if self.is_today(index) { " (today)" } else { "" };
            let mut shown = vec![format!("{}{today}", self.height_at(index))];
            let mut raw = vec![format!("{:.2}", self.units().height_unit(sample.height_m))];
            for ground in grounds {
                let step = index.checked_sub(1);
                let change = step.map(|step| &ground.steps[step]);
                shown.push(self.area(ground.areas[index]));
                shown.push(step.map_or_else(
                    || "—".to_string(),
                    |step| self.signed_area(ground.areas[index] - ground.areas[step]),
                ));
                raw.push(ground.cells[index].len().to_string());
                raw.push(format!(
                    "{:.4}",
                    self.units().area_unit(ground.areas[index])
                ));
                raw.push(change.map_or_else(String::new, |change| change.gained.len().to_string()));
                raw.push(change.map_or_else(String::new, |change| change.lost.len().to_string()));
                if population {
                    let total = self.population(index, ground.direction);
                    shown.push(Self::population_text(total));
                    raw.push(
                        total.map_or_else(String::new, |total| format!("{:.0}", total.people)),
                    );
                    raw.push(total.map_or_else(String::new, |total| total.partial.to_string()));
                }
                if links {
                    let count = self.links_at(index, ground.direction).len().to_string();
                    shown.push(count.clone());
                    raw.push(count);
                }
            }
            csv.push_str(&raw.join(","));
            csv.push('\n');
            html.push_str("<tr>");
            for value in shown {
                let _ = write!(html, "<td>{value}</td>");
            }
            html.push_str("</tr>");
        }
        let _ = write!(
            html,
            "</tbody></table></div><p><a download=\"{}height-results.csv\" href=\"{}\">\
             Download these numbers (CSV)</a></p>",
            super::file_stem(self.name()),
            data_uri("text/csv", csv.as_bytes())
        );
        html
    }

    /// The radio settings, for readers who want them; the warning and map credit stay visible.
    fn footer(&self, two_way: bool) -> String {
        let mut receiver = format!(
            "Receiver {}: {} antenna, {:.1} dBm sensitivity",
            self.assumptions.receiver_name,
            self.height(self.assumptions.receiver_height_m),
            self.assumptions.receiver_sensitivity_dbm
        );
        if two_way {
            let _ = write!(
                receiver,
                ", {:.1} dBm transmit power",
                self.assumptions.receiver_tx_power_dbm
            );
        }
        let facts = [
            format!("{} MHz", self.model.frequency_mhz),
            format!(
                "Ground counts as covered at {} dB signal-to-noise or better",
                self.assumptions.threshold_db
            ),
            receiver,
            format!("Range {}", self.units().distance(self.model.range_m)),
            format!(
                "Cell size {}",
                self.units().distance(self.model.hex_resolution_m)
            ),
            format!("RidgeCast {}", env!("CARGO_PKG_VERSION")),
        ];
        let facts: Vec<_> = facts.iter().map(|fact| escape(fact)).collect();
        let mut html = String::new();
        for note in self.notes {
            let _ = write!(html, "<p>{}</p>", escape(note));
        }
        let credit = self
            .basemap
            .and(attribution(self.options.base_map))
            .map_or_else(String::new, |credit| format!("<br>{}", escape(credit)));
        let _ = write!(
            html,
            "<details><summary>How this was modeled</summary><p>{}</p></details>\
             <footer>These are computer predictions, not measurements. Check actual reception \
             on site.{credit}</footer>",
            facts.join(" · ")
        );
        html
    }

    /// Worker only: builds the whole document. `cancel` is live only while it holds 1.
    pub(super) fn render(&self, cancel: &AtomicU64) -> Result<String, String> {
        if self.frames.len() < 2 || self.samples.len() != self.frames.len() {
            return Err("A web page needs coverage at two or more heights.".to_string());
        }
        let two_way = !self.two_way_frames.is_empty();
        if two_way && self.two_way_frames.len() != self.frames.len() {
            return Err("Two-way coverage is missing a height.".to_string());
        }
        let threshold = self.assumptions.threshold_db;
        let mut grounds = vec![Ground::new(
            Direction::Outbound,
            super::covered_cells(self.frames, threshold),
        )];
        if two_way {
            grounds.push(Ground::new(
                Direction::TwoWay,
                super::two_way_cells(self.frames, self.two_way_frames, threshold),
            ));
        }
        // Ground unknown at any height is left out of every comparison, and shown as such.
        let mut seen = HashSet::new();
        let unknown: Vec<&HexCell> = self
            .frames
            .iter()
            .flat_map(|(_, cells)| cells)
            .filter(|cell| cell.unavailable_offline)
            .filter(|cell| super::cell_key(cell).is_some_and(|key| seen.insert(key)))
            .collect();
        let last = self.samples.len() - 1;
        let views: Vec<String> = (0..self.frames.len())
            .map(|index| index.to_string())
            .chain(["c".to_string()])
            .collect();

        // Sized so a whole map fits on screen without distorting it or its basemap; on narrow
        // screens the labels are enlarged to stay readable on the shrunken map.
        let font = font_size(self.geometry.width);
        let mut rules = format!(
            ".map{{width:min(100%,calc(80vh*{}/{}))}}\
             @media(max-width:700px){{.map .name{{font-size:{:.0}px;stroke-width:{:.0}px}}}}",
            self.geometry.width,
            self.geometry.height,
            font * 1.8,
            font * 0.45
        );
        // A rule shows the chosen view; every radio button precedes every view.
        for ground in &grounds {
            let direction = ground.direction.id();
            let chosen = if two_way {
                format!("#d{direction}:checked~")
            } else {
                String::new()
            };
            for view in &views {
                let _ = write!(
                    rules,
                    "{chosen}#v{view}:checked~#p{direction}{view}{{display:grid}}"
                );
            }
        }
        // The basemap is stored once and shared by every map.
        if let Some(basemap) = self.basemap {
            let _ = write!(
                rules,
                ".map{{background-image:url({})}}",
                jpeg_data_uri(basemap, self.geometry)?
            );
        }

        let name = escape(self.name());
        let mut html = format!(
            "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <title>RidgeCast • {name} height study</title><style>{STYLE}{rules}</style></head>\
             <body><main><header>RIDGECAST / HEIGHT STUDY</header><h1>{name}</h1>"
        );
        if !self.intro.is_empty() {
            let _ = write!(html, "<p>{}</p>", escape(self.intro));
        }
        let today = self.model.today_m;
        let outside = if today > self.samples[last].height_m + 0.05 {
            ", taller than any height shown here"
        } else if today < self.samples[0].height_m - 0.05 {
            ", shorter than any height shown here"
        } else {
            ""
        };
        let _ = write!(
            html,
            "<p>How much does antenna height matter? Today it is {} {}{outside}. Colored ground is where \
             a receiver held {} up can hear {name}. Pick a height, or use the arrow keys.</p>\
             <fieldset>",
            self.height(self.model.today_m),
            self.above(),
            self.height(self.assumptions.receiver_height_m)
        );
        if two_way {
            let _ = write!(
                html,
                "<legend>Two-way means {name} can also hear you, so you can talk back.</legend>\
                 <input type=\"radio\" name=\"direction\" id=\"do\" checked>\
                 <label for=\"do\">{}</label>\
                 <input type=\"radio\" name=\"direction\" id=\"dt\">\
                 <label for=\"dt\">{}</label><div class=\"row\"></div>",
                Self::direction_label(Direction::Outbound),
                Self::direction_label(Direction::TwoWay)
            );
            // The verdict follows the chosen direction.
            html.push_str(
                "<style>.take{display:none}#do:checked~#ko,#dt:checked~#kt{display:block}</style>",
            );
        } else {
            html.push_str("<legend>Antenna height</legend>");
        }
        for (index, view) in views.iter().enumerate() {
            let label = if index > last {
                format!("{} → {} changes", self.height_at(0), self.height_at(last))
            } else if self.is_today(index) {
                format!("{} (today)", self.height_at(index))
            } else {
                self.height_at(index)
            };
            let checked = if index == 0 { " checked" } else { "" };
            let _ = write!(
                html,
                "<input type=\"radio\" name=\"view\" id=\"v{view}\"{checked}>\
                 <label for=\"v{view}\">{label}</label>"
            );
        }
        for ground in &grounds {
            let _ = write!(
                html,
                "<p class=\"take\" id=\"k{}\">{}</p>",
                ground.direction.id(),
                self.takeaway(ground, &grounds)
            );
        }
        for ground in &grounds {
            for index in 0..=last {
                check(cancel)?;
                html.push_str(&self.height_view(index, ground, &grounds, &unknown, cancel)?);
            }
            html.push_str(&self.change_view(ground, &grounds, &unknown, cancel)?);
        }
        html.push_str("</fieldset>");
        html.push_str(&self.table(&grounds));
        html.push_str(&self.footer(two_way));
        html.push_str("</main></body></html>\n");
        check(cancel)?;
        Ok(html)
    }
}

/// Cells covered at one height but not the other.
struct Change<'a> {
    gained: Vec<&'a HexCell>,
    lost: Vec<&'a HexCell>,
}

impl<'a> Change<'a> {
    /// `before` and `after` come from `covered_cells`, so both hold only comparable ground.
    fn between(before: &[&'a HexCell], after: &[&'a HexCell]) -> Self {
        let only_in = |cells: &[&'a HexCell], other: &[&'a HexCell]| {
            let other: HashSet<_> = other
                .iter()
                .filter_map(|cell| super::cell_key(cell))
                .collect();
            cells
                .iter()
                .copied()
                .filter(|cell| super::cell_key(cell).is_some_and(|key| !other.contains(&key)))
                .collect()
        };
        Self {
            gained: only_in(after, before),
            lost: only_in(before, after),
        }
    }
}

/// One entry of a map's color key.
fn swatch(color: &str, label: &str) -> String {
    format!(
        "<span><i style=\"background:{color}\"></i>{}</span>",
        escape(label)
    )
}

/// Map label size in image pixels.
fn font_size(width: u32) -> f32 {
    (width as f32 / 65.0).max(12.0)
}

fn attribution(base_map: BaseMap) -> Option<&'static str> {
    match base_map {
        BaseMap::None => None,
        BaseMap::Road => Some("Map © OpenStreetMap contributors"),
        BaseMap::Topographic => {
            Some("Map © OpenStreetMap contributors, SRTM | © OpenTopoMap (CC-BY-SA)")
        }
        BaseMap::Satellite => {
            Some("Imagery: Esri, Maxar, Earthstar Geographics, and the GIS User Community")
        }
    }
}

/// The largest 1, 2 or 5 times a power of ten that does not exceed `value`.
fn round_down(value: f64) -> f64 {
    let magnitude = 10f64.powf(value.log10().floor());
    [5.0, 2.0, 1.0]
        .into_iter()
        .map(|factor| factor * magnitude)
        .find(|step| *step <= value)
        .unwrap_or(magnitude)
}

/// The gap between four grid lines that reach `largest`: 1, 2, 2.5 or 5 times a power of ten.
fn tick_step(largest: f64) -> f64 {
    let wanted = largest / 4.0;
    if !(wanted.is_finite() && wanted > 0.0) {
        return 0.25;
    }
    let magnitude = 10f64.powf(wanted.log10().floor());
    [1.0, 2.0, 2.5, 5.0]
        .into_iter()
        .map(|factor| factor * magnitude)
        .find(|step| *step >= wanted)
        .unwrap_or(10.0 * magnitude)
}

/// An axis label with only as many decimals as the gap between grid lines needs.
fn short_number(value: f64, tick: f64) -> String {
    let decimals = (0..4)
        .find(|&decimals| {
            let scaled = tick * 10f64.powi(decimals);
            (scaled - scaled.round()).abs() < 1e-6
        })
        .unwrap_or(4) as usize;
    format!("{value:.decimals$}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(lon: f64, snr_db: f64) -> HexCell {
        HexCell {
            polygon: vec![(0.0, lon), (0.01, lon), (0.01, lon + 0.01)],
            color_rgba: (0, 200, 0, 150),
            snr_db,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    /// What a test changes about the page it renders.
    #[derive(Default)]
    struct Options<'a> {
        two_way: &'a [CoverageFrame],
        links: &'a [HeightLinks],
        basemap: Option<&'a [u8]>,
        intro: &'a str,
        smooth: bool,
        canceled: bool,
    }

    fn render_with(frames: &[CoverageFrame], options: Options<'_>) -> Result<String, String> {
        let samples = super::super::coverage_samples(frames, 0.0);
        let sites = [Site {
            id: 1,
            name: "Hill <script> & \"mast\"".to_string(),
            lat: 0.005,
            lon: 0.005,
        }];
        let positions = HashMap::from([(1, (0.005, 0.005)), (2, (0.006, 0.006))]);
        let assumptions = StudyAssumptions {
            receiver_name: "Portable".to_string(),
            receiver_height_m: 1.5,
            receiver_sensitivity_dbm: -120.0,
            receiver_tx_power_dbm: 14.0,
            threshold_db: 0.0,
        };
        // Zoom 12 over the two cells, 128 by 64 pixels.
        let world_size = 256.0 * 4096.0;
        let geometry = ViewportGeometry {
            world_size,
            x0: world_size / 2.0,
            y0: world_size / 2.0 - 48.0,
            width: 128,
            height: 64,
        };
        Page {
            geometry,
            options: GifOptions::default(),
            frames,
            two_way_frames: options.two_way,
            samples: &samples,
            link_frames: options.links,
            show_links: true,
            transmitter: 1,
            sites: &sites,
            positions: &positions,
            assumptions: &assumptions,
            model: ModelFacts {
                frequency_mhz: 915.0,
                range_m: 5_000.0,
                hex_resolution_m: 50.0,
                today_m: 5.0,
                above_surface: false,
                colors: CoverageColorScale {
                    good: 20.0,
                    fair: 10.0,
                    marginal: 0.0,
                    smooth: options.smooth,
                },
            },
            notes: &[],
            intro: options.intro,
            basemap: options.basemap,
        }
        .render(&AtomicU64::new(u64::from(!options.canceled)))
    }

    fn render(frames: &[CoverageFrame]) -> Result<String, String> {
        render_with(frames, Options::default())
    }

    fn frames() -> Vec<CoverageFrame> {
        vec![
            (5.0, vec![cell(0.0, 5.0), cell(0.02, -5.0)]),
            (10.0, vec![cell(0.0, 5.0), cell(0.02, 5.0)]),
        ]
    }

    #[test]
    fn page_has_a_view_per_height_and_one_for_the_changes() {
        let html = render(&frames()).unwrap();
        for id in ["po0", "po1", "poc"] {
            assert!(html.contains(&format!("id=\"{id}\"")), "no view {id}");
        }
        assert!(html.contains("#vc:checked~#poc{display:grid}"));
        assert!(html.contains("5 m → 10 m changes"));
        assert!(html.contains("5 m (today)"));
        assert!(html.contains("Today it is 5 m above ground."));
        assert!(html.contains("(+100%)"));
        assert!(html.contains("<dt>Lost</dt><dd>None</dd>"));
        assert!(!html.contains("-0.00"), "negative zero area");
        assert!(
            !html.contains("id=\"dt\""),
            "no two-way switch without data"
        );
        assert!(!html.contains("No terrain data"));
        assert!(html.contains("data:image/png;base64,"));
        assert!(html.contains("data:text/csv;base64,"));
    }

    #[test]
    fn two_way_data_adds_a_direction_switch_and_its_own_views() {
        let returns = vec![(5.0, vec![cell(0.0, 3.0)]), (10.0, vec![cell(0.0, 3.0)])];
        let options = |two_way| Options {
            two_way,
            ..Default::default()
        };
        let html = render_with(&frames(), options(&returns)).unwrap();
        for id in ["do", "dt", "po0", "pt0", "ptc", "kt"] {
            assert!(html.contains(&format!("id=\"{id}\"")), "no element {id}");
        }
        assert!(html.contains("#dt:checked~#v1:checked~#pt1{display:grid}"));
        assert!(html.contains("two-way works on 50% of the ground"));
        assert!(html.contains("cannot hear you"));
        assert!(html.contains("<th colspan=\"2\" scope=\"colgroup\">Two-way</th>"));
        // Hearing doubles here while two-way does not grow, so there is nothing to add.
        assert!(!html.contains("It matters more for talking back"));
        assert!(html.contains("14.0 dBm transmit power"));
        assert!(render_with(&frames(), options(&returns[..1])).is_err());
    }

    #[test]
    fn the_opening_verdict_mentions_a_much_larger_two_way_gain() {
        let outbound = vec![
            (5.0, vec![cell(0.0, 5.0), cell(0.02, 5.0)]),
            (10.0, vec![cell(0.0, 5.0), cell(0.02, 5.0)]),
        ];
        let returns = vec![
            (5.0, vec![cell(0.0, 5.0)]),
            (10.0, vec![cell(0.0, 5.0), cell(0.02, 5.0)]),
        ];
        let html = render_with(
            &outbound,
            Options {
                two_way: &returns,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("It matters more for talking back: two-way area grows by 100%."));
    }

    #[test]
    fn a_radio_heard_only_inbound_is_not_counted_as_hearing_the_transmitter() {
        let inbound = HeightLink {
            source: 2,
            target: 1,
            snr_db: 30.0,
        };
        let links = [0, 1].map(|_| HeightLinks {
            links: vec![inbound],
            ..Default::default()
        });
        let html = render_with(
            &frames(),
            Options {
                links: &links,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("<dt>Other radios that hear it</dt><dd>0</dd>"));
    }

    #[test]
    fn a_saved_height_outside_the_range_is_pointed_out() {
        // The test page's antenna is saved at 5 m.
        let higher = vec![(10.0, vec![cell(0.0, 5.0)]), (20.0, vec![cell(0.0, 5.0)])];
        let html = render(&higher).unwrap();
        assert!(html.contains("5 m above ground, shorter than any height shown here."));
        assert!(!render(&frames()).unwrap().contains("any height shown here"));
    }

    #[test]
    fn unknown_ground_is_shown_and_left_out() {
        let mut missing = cell(0.04, 0.0);
        missing.unavailable_offline = true;
        let mut frames = frames();
        frames[1].1.push(missing);
        assert!(
            render(&frames)
                .unwrap()
                .contains("No terrain data, not counted")
        );
    }

    #[test]
    fn smooth_colors_get_a_ramp_instead_of_swatches() {
        let html = render_with(
            &frames(),
            Options {
                smooth: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("linear-gradient(90deg,"));
        assert!(!render(&frames()).unwrap().contains("linear-gradient"));
    }

    #[test]
    fn page_is_self_contained_and_escapes_what_people_typed() {
        let html = render_with(
            &frames(),
            Options {
                intro: "Look <here> & there",
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!html.contains("<script"), "names must be escaped");
        assert!(html.contains("Hill &lt;script&gt; &amp; &quot;mast&quot;"));
        assert!(html.contains("Look &lt;here&gt; &amp; there"));
        for external in ["http://", "https://", "src=\""] {
            assert!(!html.contains(external), "found {external}");
        }
    }

    #[test]
    fn canceled_or_single_height_page_is_refused() {
        let canceled = Options {
            canceled: true,
            ..Default::default()
        };
        assert!(render_with(&frames(), canceled).is_err());
        assert!(render(&frames()[..1]).is_err());
    }

    #[test]
    fn basemap_is_stored_once_as_jpeg_and_credited() {
        let pixels = vec![128; 128 * 64 * 4];
        let options = Options {
            basemap: Some(&pixels),
            ..Default::default()
        };
        let html = render_with(&frames(), options).unwrap();
        assert_eq!(
            html.matches("background-image:url(data:image/jpeg").count(),
            1
        );
        assert!(html.contains("OpenStreetMap contributors"));
    }

    #[test]
    fn percentages_stay_honest_at_the_edges() {
        assert_eq!(percent(0.5, 100.0).as_deref(), Some("+<1%"));
        assert_eq!(percent(-3.0, 100.0).as_deref(), Some("−3%"));
        assert_eq!(percent(1.0, 0.0), None);
    }

    #[test]
    fn chart_ticks_are_round_and_reach_the_largest_value() {
        for (largest, step, label) in [(18.13, 5.0, "5"), (7.0, 2.0, "2"), (9.0, 2.5, "2.5")] {
            assert_eq!(tick_step(largest), step);
            assert_eq!(short_number(step, step), label);
        }
        assert!(tick_step(0.0) > 0.0);
    }

    #[test]
    fn scale_bar_lengths_are_round() {
        assert_eq!(round_down(730.0), 500.0);
        assert_eq!(round_down(2.4), 2.0);
        assert_eq!(round_down(19.0), 10.0);
    }
}
