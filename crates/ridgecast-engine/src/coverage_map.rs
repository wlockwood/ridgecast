//! Finished coverage maps: pictures a person can open without RidgeCast.
//!
//! Turns a retained coverage result into a titled map image (PNG or JPEG), a
//! Google Earth overlay (KMZ) and a self-contained web page (HTML). Nothing here
//! needs a window, so the MCP server produces the same files a script would.

mod html;
mod kmz;
mod raster;

use crate::basemap::BaseMap;
use crate::coverage_bands::{
    MISSING_TERRAIN_RGBA, STANDARD_COVERAGE_ALPHA, SignalBand, band_color_rgba,
    redundancy_color_rgba,
};
use crate::graph::models::{NodeId, NodeType};
use crate::headless::coverage::CoverageTransmitter;
use crate::headless::{CoverageArtifact, Session};
use crate::jobs::{CoverageMergeMode, CoverageMode, HexCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// More separate site layers than this make a file too large to be useful.
const MAX_SITE_LAYERS: usize = 64;

/// How a map should look.
#[derive(Clone, Debug)]
pub struct MapStyle {
    /// Background under the coverage. Fetched from the tile provider, except `None`.
    pub basemap: BaseMap,
    /// Coverage opacity, 0.1 to 1.
    pub opacity: f32,
    /// Longest image side in pixels, 512 to 8192.
    pub long_side_px: u32,
    /// Heading drawn on the map. Empty picks one from the run.
    pub title: String,
    /// Draw solved links between sites.
    pub links: bool,
    /// Never contact a tile provider.
    pub offline: bool,
    /// Explicit site references. Empty omits site layers; a sole "*" includes all.
    pub site_layers: Option<Vec<String>>,
}

impl Default for MapStyle {
    fn default() -> Self {
        Self {
            basemap: BaseMap::Road,
            opacity: 0.6,
            long_side_px: 2400,
            title: String::new(),
            links: false,
            offline: false,
            site_layers: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MapSite {
    pub id: Option<NodeId>,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// What the network knows about a run, which its cells do not carry.
#[derive(Clone, Debug, Default)]
pub struct MapContext {
    pub sites: Vec<MapSite>,
    /// Endpoint pairs as `(latitude, longitude)`.
    pub links: Vec<[(f64, f64); 2]>,
    pub notes: Vec<String>,
}

impl MapContext {
    /// Use the run's site positions. Older archives can recover markers from an
    /// unchanged session if it is still available.
    pub fn gather(
        artifact: &CoverageArtifact,
        session: Option<&Session>,
        include_links: bool,
    ) -> Self {
        let mut context = Self::default();
        if let Some(sites) = artifact
            .provenance
            .as_ref()
            .and_then(|p| p.map_sites.as_ref())
        {
            context.sites.clone_from(sites);
            if include_links {
                if let Some(session) = session.filter(|session| matching_network(artifact, session))
                {
                    context.gather_links(session);
                } else {
                    context
                        .notes
                        .push("Solved links require the unchanged source session.".into());
                }
            }
            return context;
        }
        if let Some(provenance) = &artifact.provenance {
            for transmitter in &provenance.transmitters {
                if let CoverageTransmitter::Place(place) = transmitter {
                    context.sites.push(MapSite {
                        id: None,
                        name: place.name.clone(),
                        lat: place.lat,
                        lon: place.lon,
                    });
                }
            }
        }
        let Some(session) = session else {
            if !artifact.node_ids.is_empty() {
                context.notes.push(
                    "The session this coverage came from is closed, so node markers are omitted."
                        .into(),
                );
            }
            return context;
        };
        if !artifact.node_ids.is_empty() && !matching_network(artifact, session) {
            context.notes.push(
                "The current network could not be matched to this coverage run. Node markers and links are omitted; recalculate coverage to include them.".into(),
            );
            return context;
        }
        let mut missing = 0;
        for &id in &artifact.node_ids {
            match session.mesh.resolve_node(id) {
                Some(node) if node.node_type != NodeType::Marker => context.sites.push(MapSite {
                    id: Some(id),
                    name: node.name,
                    lat: node.lat,
                    lon: node.lon,
                }),
                Some(_) => {}
                None => missing += 1,
            }
        }
        if missing > 0 {
            context.notes.push(format!(
                "{missing} transmitter(s) are no longer in the session and are not marked. \
                 Recompute coverage if the network has changed."
            ));
        }
        if include_links {
            context.gather_links(session);
        }
        context
    }

    fn gather_links(&mut self, session: &Session) {
        let shown: BTreeMap<_, _> = self
            .sites
            .iter()
            .filter_map(|site| Some((site.id?, (site.lat, site.lon))))
            .collect();
        let mut pairs = BTreeSet::new();
        for link in session.mesh.links() {
            let (a, b) = (link.source_id, link.target_id);
            if let (Some(&start), Some(&end)) = (shown.get(&a), shown.get(&b))
                && pairs.insert((a.min(b), a.max(b)))
            {
                self.links.push([start, end]);
            }
        }
    }
}

fn matching_network(artifact: &CoverageArtifact, session: &Session) -> bool {
    artifact.provenance.as_ref().is_some_and(|provenance| {
        crate::headless::coverage_archive::network_fingerprint(session)
            .is_ok_and(|fingerprint| fingerprint == provenance.network_sha256)
    })
}

/// A coloured polygon in `(latitude, longitude)`.
struct Shape<'a> {
    polygon: &'a [(f64, f64)],
    rgba: [u8; 4],
}

struct SiteLayer<'a> {
    name: String,
    shapes: Vec<Shape<'a>>,
}

struct LegendEntry {
    label: String,
    rgb: [u8; 3],
}

#[derive(Clone, Copy, Debug)]
struct Extent {
    west: f64,
    east: f64,
    south: f64,
    north: f64,
}

/// Everything the three writers share.
struct Scene<'a> {
    title: String,
    subtitle: String,
    shapes: Vec<Shape<'a>>,
    layers: Vec<SiteLayer<'a>>,
    layer_long_side_px: u32,
    legend: Vec<LegendEntry>,
    site_legend: Vec<LegendEntry>,
    sites: &'a [MapSite],
    links: &'a [[(f64, f64); 2]],
    extent: Extent,
}

/// Which files to write. Each path is used as given.
#[derive(Clone, Copy, Debug, Default)]
pub struct MapOutputs<'a> {
    pub png: Option<&'a Path>,
    pub jpeg: Option<&'a Path>,
    pub kmz: Option<&'a Path>,
    pub html: Option<&'a Path>,
}

/// Renders the requested files and returns anything the reader should know.
pub fn write_maps(
    artifact: &CoverageArtifact,
    context: &MapContext,
    style: &MapStyle,
    outputs: MapOutputs<'_>,
) -> Result<Vec<String>, String> {
    if !(0.1..=1.0).contains(&style.opacity) {
        return Err(format!(
            "opacity must lie within 0.1..1; got {}",
            style.opacity
        ));
    }
    if !(512..=8192).contains(&style.long_side_px) {
        return Err(format!(
            "image_size must lie within 512..8192 pixels; got {}",
            style.long_side_px
        ));
    }
    let mut notes = context.notes.clone();
    let scene = build_scene(artifact, context, style, outputs, &mut notes)?;
    if outputs.png.is_some() || outputs.jpeg.is_some() {
        let image = raster::render_picture(&scene, style, &mut notes)?;
        if let Some(path) = outputs.png {
            image
                .save_with_format(path, image::ImageFormat::Png)
                .map_err(|error| format!("could not write the PNG map: {error}"))?;
        }
        if let Some(path) = outputs.jpeg {
            let rgb = image::DynamicImage::ImageRgba8(image).to_rgb8();
            let file = std::fs::File::create(path)
                .map_err(|error| format!("could not write the JPEG map: {error}"))?;
            let mut writer = std::io::BufWriter::new(file);
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 90)
                .encode_image(&rgb)
                .and_then(|()| std::io::Write::flush(&mut writer).map_err(Into::into))
                .map_err(|error| format!("could not write the JPEG map: {error}"))?;
        }
    }
    if let Some(path) = outputs.kmz {
        kmz::write(&scene, style, path)?;
    }
    if let Some(path) = outputs.html {
        html::write(&scene, style, path)?;
    }
    Ok(notes)
}

fn visible_color(cell: &HexCell) -> Option<[u8; 4]> {
    let (r, g, b, a) = if cell.color_rgba.3 == 0 && cell.unavailable_offline {
        MISSING_TERRAIN_RGBA
    } else {
        cell.color_rgba
    };
    (a != 0).then_some([r, g, b, a])
}

fn build_scene<'a>(
    artifact: &'a CoverageArtifact,
    context: &'a MapContext,
    style: &MapStyle,
    outputs: MapOutputs<'_>,
    notes: &mut Vec<String>,
) -> Result<Scene<'a>, String> {
    let shapes: Vec<Shape<'a>> = artifact
        .cells
        .iter()
        .filter_map(|cell| {
            visible_color(cell).map(|rgba| Shape {
                polygon: &cell.polygon,
                rgba,
            })
        })
        .collect();
    let layers = if outputs.html.is_some() || outputs.kmz.is_some() {
        if style.site_layers.is_some()
            || matches!(
                artifact.merge_mode,
                CoverageMergeMode::BestUnit | CoverageMergeMode::Redundancy
            )
        {
            site_layers(artifact, style.site_layers.as_deref(), notes)?
        } else {
            Vec::new()
        }
    } else if style.site_layers.is_some() {
        return Err("site_layers requires an HTML or KMZ export".into());
    } else {
        Vec::new()
    };
    if shapes.is_empty() && layers.is_empty() {
        return Err("this coverage result has no visible cells, so there is no map to draw".into());
    }
    // Bound raster work across all site layers while keeping the combined map at
    // the requested size. The individual layers are encoded one at a time.
    let layer_long_side_px = style
        .long_side_px
        .min((128_000_000.0 / layers.len().max(1) as f64).sqrt() as u32);
    if !layers.is_empty() && layer_long_side_px < style.long_side_px {
        notes.push(format!("Site layers use up to {layer_long_side_px} pixels on the longest side to fit the export pixel budget."));
    }

    let mut extent = Extent {
        west: f64::INFINITY,
        east: f64::NEG_INFINITY,
        south: f64::INFINITY,
        north: f64::NEG_INFINITY,
    };
    let points = shapes
        .iter()
        .chain(layers.iter().flat_map(|layer| &layer.shapes))
        .flat_map(|shape| shape.polygon.iter().copied())
        .chain(context.sites.iter().map(|site| (site.lat, site.lon)));
    for (lat, lon) in points {
        if lat.is_finite() && lon.is_finite() {
            extent.west = extent.west.min(lon);
            extent.east = extent.east.max(lon);
            extent.south = extent.south.min(lat);
            extent.north = extent.north.max(lat);
        }
    }
    if !(extent.east - extent.west).is_finite()
        || extent.west < -180.0
        || extent.east > 180.0
        || extent.east - extent.west > 180.0
    {
        return Err("Coverage maps that cross the antimeridian are not supported.".into());
    }
    let pad_lon = (extent.east - extent.west).max(0.01) * 0.04;
    let pad_lat = (extent.north - extent.south).max(0.01) * 0.04;
    let latitude_limit =
        if outputs.png.is_some() || outputs.jpeg.is_some() || outputs.html.is_some() {
            raster::MERCATOR_LATITUDE_LIMIT
        } else {
            90.0
        };
    if extent.south < -latitude_limit || extent.north > latitude_limit {
        return Err(format!(
            "Coverage extends outside the map projection's latitude limits (±{latitude_limit:.2}°)."
        ));
    }
    extent.west = (extent.west - pad_lon).max(-180.0);
    extent.east = (extent.east + pad_lon).min(180.0);
    extent.south = (extent.south - pad_lat).max(-latitude_limit);
    extent.north = (extent.north + pad_lat).min(latitude_limit);

    let legend = legend(artifact);
    let site_legend = if layers.is_empty() {
        Vec::new()
    } else {
        signal_legend(artifact, true)
    };
    let direction = artifact
        .provenance
        .as_ref()
        .map(|provenance| match provenance.direction {
            CoverageMode::TxCoverage => " · where the sites can be heard",
            CoverageMode::RxCoverage => " · where the sites can hear",
            CoverageMode::TwoWayCoverage => " · two-way",
        })
        .unwrap_or_default();
    let title = if style.title.trim().is_empty() {
        match context.sites.as_slice() {
            [site] if transmitter_count(artifact) == 1 => {
                format!(
                    "{} coverage",
                    site.name.chars().take(100).collect::<String>()
                )
            }
            _ => "Network coverage".to_string(),
        }
    } else {
        style.title.trim().chars().take(120).collect()
    };
    let transmitters = transmitter_count(artifact);
    Ok(Scene {
        title,
        subtitle: format!(
            "Predicted · {transmitters} site(s) · {:.0} m cells{direction}",
            artifact.resolution_m
        ),
        shapes,
        layers,
        layer_long_side_px,
        legend,
        site_legend,
        sites: &context.sites,
        links: if style.links { &context.links } else { &[] },
        extent,
    })
}

pub(crate) fn transmitter_count(artifact: &CoverageArtifact) -> usize {
    artifact
        .provenance
        .as_ref()
        .map_or(artifact.node_ids.len(), |p| p.transmitters.len())
}

fn legend(artifact: &CoverageArtifact) -> Vec<LegendEntry> {
    let entry = |label: String, (r, g, b, _): (u8, u8, u8, u8)| LegendEntry {
        label,
        rgb: [r, g, b],
    };
    let mut entries = Vec::new();
    // With one transmitter the site-aware modes colour by signal strength, not owner.
    let transmitters = transmitter_count(artifact);
    match artifact.merge_mode {
        CoverageMergeMode::Redundancy => {
            for (count, label) in ["No site", "1 site", "2 sites", "3 or more sites"]
                .into_iter()
                .enumerate()
            {
                let color = redundancy_color_rgba(count);
                if artifact.cells.iter().any(|cell| cell.color_rgba == color) {
                    entries.push(entry(label.into(), color));
                }
            }
        }
        CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage if transmitters > 1 => {
            let mut owners = BTreeMap::new();
            for cell in &artifact.cells {
                if cell.color_rgba.3 != 0
                    && let Some(best) = &cell.best_unit
                    && let Some(node) = best.nodes.get(best.winner_index as usize)
                {
                    owners
                        .entry(node.id)
                        .or_insert((&node.name, cell.color_rgba));
                }
            }
            let mut owners = owners.into_iter().collect::<Vec<_>>();
            owners.sort_by_key(|&(_, (name, _))| name);
            for group in owners.chunk_by(|(_, (a, _)), (_, (b, _))| a == b) {
                entries.extend(group.iter().map(|&(id, (name, color))| {
                    let label = if group.len() == 1 {
                        name.clone()
                    } else {
                        format!("{name} (#{id})")
                    };
                    entry(label, color)
                }));
            }
        }
        _ => {
            let poor = artifact.cells.iter().any(|cell| {
                cell.color_rgba.3 != 0
                    && !cell.unavailable_offline
                    && cell.snr_db <= artifact.snr_marginal
            });
            entries = signal_legend(artifact, poor);
        }
    }
    if artifact.cells.iter().any(|cell| cell.unavailable_offline) {
        entries.push(entry("No terrain data".into(), MISSING_TERRAIN_RGBA));
    }
    entries
}

fn signal_legend(artifact: &CoverageArtifact, include_poor: bool) -> Vec<LegendEntry> {
    let (good, fair, marginal) = (artifact.snr_good, artifact.snr_fair, artifact.snr_marginal);
    [
        (SignalBand::Good, format!("≥ {good:.0} dB")),
        (SignalBand::Fair, format!("{fair:.0} to {good:.0} dB")),
        (
            SignalBand::Marginal,
            format!("{marginal:.0} to {fair:.0} dB"),
        ),
        (SignalBand::Poor, format!("≤ {marginal:.0} dB")),
    ]
    .into_iter()
    .take(if include_poor { 4 } else { 3 })
    .map(|(band, range)| {
        let (r, g, b) = band.rgb();
        LegendEntry {
            label: format!("{} ({range})", band.label()),
            rgb: [r, g, b],
        }
    })
    .collect()
}

/// One layer per site, from the per-site margins that the site-aware merge modes keep.
fn site_layers<'a>(
    artifact: &'a CoverageArtifact,
    selection: Option<&[String]>,
    notes: &mut Vec<String>,
) -> Result<Vec<SiteLayer<'a>>, String> {
    if selection.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let minimum = artifact
        .provenance
        .as_ref()
        .and_then(|provenance| provenance.minimum_margin_db)
        .unwrap_or(artifact.snr_marginal);
    let qualified = |cell: &'a HexCell| {
        cell.best_unit.iter().flat_map(move |best| {
            best.margins.iter().filter_map(move |margin| {
                let db = f64::from(margin.fade_margin_db);
                let node = best.nodes.get(margin.node_index as usize)?;
                (db.is_finite() && db >= minimum).then_some((node, db))
            })
        })
    };
    let mut sites = BTreeMap::new();
    for cell in &artifact.cells {
        for (node, _) in qualified(cell) {
            sites.entry(node.id).or_insert(&node.name);
        }
    }
    let selected: BTreeSet<_> = match selection {
        Some(_) if sites.is_empty() => {
            return Err("This result has no retained qualifying site margins. Run best_unit or redundancy to get individual site layers.".into());
        }
        Some([all]) if all == "*" => sites.keys().copied().collect(),
        Some(references) => references
            .iter()
            .map(|reference| {
                let reference = reference.trim();
                if let Ok(id) = reference.trim_start_matches('#').parse::<NodeId>()
                    && sites.contains_key(&id)
                {
                    return Ok(id);
                }
                let mut matches = sites
                    .iter()
                    .filter(|(_, name)| name.eq_ignore_ascii_case(reference));
                match (matches.next(), matches.next()) {
                    (Some((&id, _)), None) => Ok(id),
                    (Some(_), Some(_)) => Err(format!(
                        "Site layer {reference:?} is ambiguous; use its node ID."
                    )),
                    _ => Err(format!(
                        "No qualifying site layer for {reference:?} in this result."
                    )),
                }
            })
            .collect::<Result<_, _>>()?,
        None => sites.keys().take(MAX_SITE_LAYERS).copied().collect(),
    };
    if selection.is_none() && sites.len() > MAX_SITE_LAYERS {
        notes.push(format!(
            "Only the first {MAX_SITE_LAYERS} of {} per-site layers are included.",
            sites.len()
        ));
    }
    let mut layers: BTreeMap<_, _> = sites
        .into_iter()
        .filter(|(id, _)| selected.contains(id))
        .map(|(id, name)| {
            (
                id,
                SiteLayer {
                    name: name.clone(),
                    shapes: Vec::new(),
                },
            )
        })
        .collect();
    for cell in &artifact.cells {
        for (node, db) in qualified(cell) {
            let Some(layer) = layers.get_mut(&node.id) else {
                continue;
            };
            let (r, g, b, a) = band_color_rgba(
                db,
                artifact.snr_good,
                artifact.snr_fair,
                artifact.snr_marginal,
                STANDARD_COVERAGE_ALPHA,
            );
            layer.shapes.push(Shape {
                polygon: &cell.polygon,
                rgba: [r, g, b, a],
            });
        }
    }
    Ok(layers.into_values().collect())
}

#[cfg(test)]
mod tests;
