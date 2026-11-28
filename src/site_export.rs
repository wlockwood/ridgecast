//! Import/export for Site Finder results: JSON round-trips of the full result
//! set (long scans are expensive to repeat) and a PNG export that re-renders
//! the heatmap over freshly fetched basemap tiles at a chosen zoom level.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::jobs::SiteFinderResult;

/// Versioned on-disk form of a site finder session.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SiteFinderExport {
    pub version: u32,
    /// Evaluation resolution of the base grid, meters.
    pub resolution_m: f64,
    /// Base grid results.
    #[serde(deserialize_with = "deserialize_bounded_results")]
    pub results: Arc<crate::site_results::SiteResults>,
    /// Recursion/subdivide overlay results, coarse-to-fine.
    #[serde(default, deserialize_with = "deserialize_bounded_results")]
    pub overlay_results: Arc<crate::site_results::SiteResults>,
    /// None means that the original calculation inputs are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<crate::engine::site_assumptions::SiteScanAssumptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_suppression: Option<SiteScoreDisplay>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SiteScoreDisplay {
    pub radius: u32,
    pub jealousy: f32,
}

/// Writes a version 2 export without assumptions (the calculation inputs are not known here).
/// Blocking file I/O; call from a worker, not the UI thread.
pub fn save_results_json(
    path: &Path,
    resolution_m: f64,
    results: &(impl crate::site_results::SiteResultSource + ?Sized),
    overlay_results: &(impl crate::site_results::SiteResultSource + ?Sized),
) -> anyhow::Result<()> {
    let export = SiteFinderExport {
        version: 2,
        resolution_m,
        results: Arc::new(results.to_vec().into()),
        overlay_results: Arc::new(overlay_results.to_vec().into()),
        assumptions: None,
        display_suppression: None,
    };
    export
        .save_cancellable(path, &Default::default())
        .map_err(anyhow::Error::msg)
}

/// Reads and validates an export, rejecting files over `MAX_RESULTS_FILE_BYTES`. The size is
/// enforced twice: by metadata up front and by a `take` limit in case the file grows or lies.
/// Blocking file I/O; call from a worker.
pub fn load_results_json(path: &PathBuf) -> anyhow::Result<SiteFinderExport> {
    if std::fs::metadata(path)?.len() > MAX_RESULTS_FILE_BYTES {
        anyhow::bail!("Site Finder JSON exceeds the 64 MiB import limit.");
    }
    let file = std::fs::File::open(path)?;
    use std::io::Read;
    let mut reader = std::io::BufReader::new(file.take(MAX_RESULTS_FILE_BYTES + 1));
    let mut export: SiteFinderExport = serde_json::from_reader(&mut reader)?;
    if reader.get_ref().limit() == 0 {
        anyhow::bail!("Site Finder JSON exceeds the 64 MiB import limit.");
    }
    export.validate()?;
    // Older files may lack base_score (serde default = 0); reconstruct it from
    // the displayed score so cluster suppression has something to work from.
    for res in Arc::make_mut(&mut export.results)
        .iter_mut()
        .chain(Arc::make_mut(&mut export.overlay_results).iter_mut())
    {
        if export.version == 1 && res.base_score == 0.0 && res.score != 0.0 {
            res.base_score = res.score;
        }
    }
    Ok(export)
}

const MAX_RESULTS_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXPORTED_CANDIDATES: usize = 500_000;

fn deserialize_bounded_results<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Arc<crate::site_results::SiteResults>, D::Error> {
    struct BoundedResults;
    impl<'de> serde::de::Visitor<'de> for BoundedResults {
        type Value = Arc<crate::site_results::SiteResults>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("at most 500000 Site Finder results")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            // Ignore untrusted size hints and enforce the bound as elements arrive.
            let mut results = Vec::new();
            while let Some(result) = sequence.next_element()? {
                if results.len() == MAX_EXPORTED_CANDIDATES {
                    return Err(serde::de::Error::custom(
                        "Site Finder results exceed the 500000 candidate limit",
                    ));
                }
                results.push(result);
            }
            Ok(Arc::new(results.into()))
        }
    }
    deserializer.deserialize_seq(BoundedResults)
}

impl SiteFinderExport {
    /// Checks version, ranges, and finiteness of imported data so later code can index and
    /// divide by it without panicking. Run on both load and save.
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(display) = self.display_suppression
            && (display.radius > 32
                || !display.jealousy.is_finite()
                || !(0.0..=1.0).contains(&display.jealousy))
        {
            anyhow::bail!("Invalid display suppression.");
        }
        if !(1..=2).contains(&self.version) {
            anyhow::bail!("Unsupported Site Finder result version {}.", self.version);
        }
        if !self.resolution_m.is_finite() || self.resolution_m <= 0.0 {
            anyhow::bail!("Invalid result resolution.");
        }
        if self
            .results
            .len()
            .saturating_add(self.overlay_results.len())
            > MAX_EXPORTED_CANDIDATES
        {
            anyhow::bail!("Site Finder results exceed the 500000 candidate limit.");
        }
        for result in self.results.iter().chain(self.overlay_results.iter()) {
            if !valid_coordinate(result.lat, result.lon)
                || !result.score.is_finite()
                || !result.base_score.is_finite()
                || !result.resolution_m.is_finite()
                || result.resolution_m <= 0.0
            {
                anyhow::bail!("Site Finder result contains a non-finite or out-of-range value.");
            }
            if let Some(origin) = result.evaluated_origin
                && (!valid_coordinate(origin.lat, origin.lon) || !origin.elevation_m.is_finite())
            {
                anyhow::bail!("Invalid evaluated site origin.");
            }
        }
        if let Some(assumptions) = &self.assumptions {
            assumptions.validate().map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    /// Validates, then writes via `control.publish` (temporary file renamed into place, so a
    /// cancelled or failed save leaves any existing file alone). Output is capped at
    /// `MAX_RESULTS_FILE_BYTES`.
    pub fn save_cancellable(
        &self,
        destination: &Path,
        control: &crate::export_job::ExportControl,
    ) -> Result<(), String> {
        self.validate().map_err(|error| error.to_string())?;
        control.publish(destination, |temporary| {
            let file = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
            let mut writer = control.writer(BoundedWriter {
                inner: std::io::BufWriter::new(file),
                remaining: MAX_RESULTS_FILE_BYTES as usize,
            });
            serde_json::to_writer(&mut writer, self).map_err(|error| error.to_string())?;
            use std::io::Write;
            writer.flush().map_err(|error| error.to_string())
        })
    }
}

fn valid_coordinate(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "scope", content = "selection", rename_all = "snake_case")]
pub enum CandidateExportScope {
    Full,
    TopK(usize),
    /// `(lat, lon)` pairs matched bit-for-bit against the stored center, so every tier at that
    /// center is included.
    Selected(Vec<(f64, f64)>),
    /// `[lat, lon, resolution_m]` as `f64::to_bits`, which picks out a single refinement tier.
    ExactCandidates(Vec<[u64; 3]>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateExportFormat {
    Csv,
    GeoJson,
}

/// Ranking and geometry always come from retained results, including refined tiers.
///
/// Returns the number of candidates written. Rank is the 1-based position in the global
/// score-descending order across base and overlay results (ties broken by lat, lon, then
/// resolution), so it stays stable under `Selected`/`ExactCandidates` filtering. An empty
/// scope is an error rather than an empty file. Blocking I/O; call from a worker.
pub fn export_candidates(
    export: &SiteFinderExport,
    scope: &CandidateExportScope,
    format: CandidateExportFormat,
    destination: &Path,
    control: &crate::export_job::ExportControl,
) -> Result<usize, String> {
    export.validate().map_err(|error| error.to_string())?;
    let mut results: Vec<_> = export
        .results
        .iter()
        .chain(export.overlay_results.iter())
        .cloned()
        .collect();
    results.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.lat.total_cmp(&right.lat))
            .then_with(|| left.lon.total_cmp(&right.lon))
            .then_with(|| left.resolution_m.total_cmp(&right.resolution_m))
    });
    let selected = if let CandidateExportScope::Selected(coordinates) = scope {
        if coordinates.len() > MAX_EXPORTED_CANDIDATES
            || coordinates
                .iter()
                .any(|&(lat, lon)| !valid_coordinate(lat, lon))
        {
            return Err("Invalid selected candidate coordinates or selection size.".into());
        }
        Some(
            coordinates
                .iter()
                .map(|&(lat, lon)| (lat.to_bits(), lon.to_bits()))
                .collect::<std::collections::HashSet<_>>(),
        )
    } else {
        None
    };
    let exact = if let CandidateExportScope::ExactCandidates(keys) = scope {
        if keys.len() > MAX_EXPORTED_CANDIDATES
            || keys.iter().any(|key| {
                let resolution = f64::from_bits(key[2]);
                !valid_coordinate(f64::from_bits(key[0]), f64::from_bits(key[1]))
                    || !resolution.is_finite()
                    || resolution <= 0.0
            })
        {
            return Err("Invalid selected candidate identities or selection size.".into());
        }
        Some(
            keys.iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>(),
        )
    } else {
        None
    };
    let ranked: Vec<_> = results
        .into_iter()
        .enumerate()
        .filter(|(index, result)| match scope {
            CandidateExportScope::Full => true,
            CandidateExportScope::TopK(limit) => *index < *limit,
            CandidateExportScope::Selected(_) => selected.as_ref().is_some_and(|selected| {
                selected.contains(&(result.lat.to_bits(), result.lon.to_bits()))
            }),
            CandidateExportScope::ExactCandidates(_) => exact.as_ref().is_some_and(|keys| {
                keys.contains(&[
                    result.lat.to_bits(),
                    result.lon.to_bits(),
                    result.resolution_m.to_bits(),
                ])
            }),
        })
        .collect();
    if matches!(scope, CandidateExportScope::TopK(0)) || ranked.is_empty() {
        return Err("The selected candidate export scope is empty.".into());
    }
    // The provenance JSON is hashed into an id carried on every row; CSV embeds the full text
    // only on the first row so the file does not repeat it per candidate.
    let provenance = serde_json::to_string(&serde_json::json!({"original":export.assumptions,"display_suppression":export.display_suppression,"export_scope":scope})).map_err(|error| error.to_string())?;
    use sha2::Digest;
    let provenance_id = format!("sha256:{:x}", sha2::Sha256::digest(provenance.as_bytes()));
    control.publish(destination, |temporary| {
        use std::io::Write;
        let file = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
        let mut out = control.writer(std::io::BufWriter::new(file));
        match format {
            CandidateExportFormat::Csv => {
                writeln!(out, "rank,score,raw_score,count_good,count_fair,count_marginal,count_none,count_unavailable,resolution_m,center_lat,center_lon,evaluated_lat,evaluated_lon,elevation_m,origin_reference,provenance_id,assumptions_json").map_err(|error| error.to_string())?;
                for (position, (index, result)) in ranked.iter().enumerate() {
                    control.check()?;
                    let origin = result.evaluated_origin.map(|origin| (origin.lat.to_string(), origin.lon.to_string(), origin.elevation_m.to_string(), format!("{:?}", origin.reference))).unwrap_or_else(|| (String::new(), String::new(), String::new(), "unknown".into()));
                    writeln!(out, "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}", index + 1, result.score, result.base_score, result.count_good, result.count_fair, result.count_marg, result.count_none, result.count_unavailable, result.resolution_m, result.lat, result.lon, origin.0, origin.1, origin.2, origin.3, provenance_id, csv_quote(if position == 0 { &provenance } else { "" })).map_err(|error| error.to_string())?;
                }
            }
            CandidateExportFormat::GeoJson => {
                write!(out, "{{\"type\":\"FeatureCollection\",\"ridgecast_provenance_id\":\"{provenance_id}\",\"ridgecast_provenance\":{provenance},\"features\":[").map_err(|error| error.to_string())?;
                for (position, (index, result)) in ranked.iter().enumerate() {
                    control.check()?;
                    if position > 0 { write!(out, ",").map_err(|error| error.to_string())?; }
                    let (lat, lon) = result.evaluated_origin.map(|origin| (origin.lat, origin.lon)).unwrap_or((result.lat, result.lon));
                    let feature = serde_json::json!({"type":"Feature","geometry":{"type":"Point","coordinates":[lon,lat]},"properties":{"rank":index+1,"score":result.score,"raw_score":result.base_score,"count_good":result.count_good,"count_fair":result.count_fair,"count_marginal":result.count_marg,"count_none":result.count_none,"count_unavailable":result.count_unavailable,"resolution_m":result.resolution_m,"center_lat":result.lat,"center_lon":result.lon,"evaluated_origin":result.evaluated_origin,"origin_known":result.evaluated_origin.is_some(),"provenance_id":provenance_id}});
                    serde_json::to_writer(&mut out, &feature).map_err(|error| error.to_string())?;
                }
                write!(out, "]}}").map_err(|error| error.to_string())?;
            }
        }
        out.flush().map_err(|error| error.to_string())
    })?;
    Ok(ranked.len())
}

fn csv_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

struct BoundedWriter<W> {
    inner: W,
    remaining: usize,
}
impl<W: std::io::Write> std::io::Write for BoundedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 && !bytes.is_empty() {
            return Err(std::io::Error::other(format!(
                "Site Finder JSON exceeds the {} MiB file limit.",
                MAX_RESULTS_FILE_BYTES / (1024 * 1024)
            )));
        }
        let written = self
            .inner
            .write(&bytes[..bytes.len().min(self.remaining)])?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Largest PNG dimension the image export will produce; the zoom level is
/// stepped down until the result bounds fit.
const MAX_IMAGE_DIM: usize = 8192;
const TILE_SIZE: usize = 256;

/// Below this size, a rasterized outline consumes too much of the cell and
/// obscures the interior.
pub(crate) const MIN_SITE_HEX_GRID_RADIUS_PX: f32 = 8.0;

/// Returns the heatmap color for a pixel inside a pointy-topped hex. The fill
/// extends half a pixel past the true boundary to prevent raster cracks.
pub(crate) fn site_hex_pixel_color(
    dx: f32,
    dy: f32,
    radius: f32,
    fill: (u8, u8, u8),
) -> Option<(u8, u8, u8)> {
    const SQRT_3_OVER_2: f32 = 0.866_025_4;
    const ONE_OVER_SQRT_3: f32 = 0.577_350_3;
    const FILL_OVERLAP_PX: f32 = 0.5;

    let abs_dx = dx.abs();
    let abs_dy = dy.abs();
    let fill_radius = radius + FILL_OVERLAP_PX;
    if abs_dx > SQRT_3_OVER_2 * fill_radius || abs_dx * ONE_OVER_SQRT_3 + abs_dy > fill_radius {
        return None;
    }

    Some(fill)
}

/// Darkens exactly one side of each transition between rasterized hex owners.
/// Adjacent cells therefore share one outline even if their projected centers
/// round to slightly different pixel positions.
pub(crate) fn apply_single_hex_outlines_rgba(
    pixels: &mut [u8],
    owners: &[u32],
    width: usize,
    height: usize,
    color_scale: f32,
) {
    if pixels.len() != width.saturating_mul(height).saturating_mul(4)
        || owners.len() != width.saturating_mul(height)
    {
        return;
    }

    let color_scale = color_scale.clamp(0.0, 1.0);
    for y in 0..height {
        for x in 0..width {
            let index = y * width + x;
            let owner = owners[index];
            if owner == 0 {
                continue;
            }

            let mut owns_outline = false;
            for (nx, ny) in [
                (x.checked_sub(1), Some(y)),
                (x.checked_add(1).filter(|&nx| nx < width), Some(y)),
                (Some(x), y.checked_sub(1)),
                (Some(x), y.checked_add(1).filter(|&ny| ny < height)),
            ] {
                let (Some(nx), Some(ny)) = (nx, ny) else {
                    continue;
                };
                let neighbor = owners[ny * width + nx];
                if neighbor != owner && (neighbor == 0 || owner > neighbor) {
                    owns_outline = true;
                    break;
                }
            }

            if owns_outline {
                let pixel = index * 4;
                pixels[pixel] = (pixels[pixel] as f32 * color_scale).round() as u8;
                pixels[pixel + 1] = (pixels[pixel + 1] as f32 * color_scale).round() as u8;
                pixels[pixel + 2] = (pixels[pixel + 2] as f32 * color_scale).round() as u8;
            }
        }
    }
}

/// Web Mercator world pixel coordinates (origin at the northwest corner) for a world that is
/// `world_size` pixels wide, i.e. `256 * 2^zoom`.
fn lon_to_world_x(lon: f64, world_size: f64) -> f64 {
    ((lon + 180.0) / 360.0) * world_size
}

fn lat_to_world_y(lat: f64, world_size: f64) -> f64 {
    let lat_rad = lat.to_radians();
    (1.0 - (lat_rad.tan() + (1.0 / lat_rad.cos())).ln() / std::f64::consts::PI) / 2.0 * world_size
}

/// Appearance settings for the PNG export. `map_zoom` is the live map zoom; the export starts
/// there and steps down if the result area would exceed `MAX_IMAGE_DIM`.
#[derive(Clone, Copy)]
pub struct ImageExportOptions {
    pub opacity: f32,
    pub blend_mode: crate::display::OverlayBlendMode,
    pub map_zoom: f64,
    pub base_map: crate::basemap::BaseMap,
}

/// Renders the full result set over the selected basemap tiles at (approximately) the
/// given map zoom and writes a PNG. Runs on a background thread; progress and
/// the final outcome are reported through `status_tx`.
///
/// `results` must be in paint order (base grid first, then overlays
/// coarse-to-fine) so refined cells draw on top, matching the live map.
pub fn export_image(
    path: PathBuf,
    results: Vec<SiteFinderResult>,
    options: ImageExportOptions,
    status_tx: std::sync::mpsc::Sender<String>,
    wake: crate::jobs::Wake,
) {
    export_image_cancellable(
        path,
        results,
        options,
        status_tx,
        wake,
        crate::export_job::ExportControl::default(),
    );
}

/// Spawns the export on a worker thread and returns immediately. The final message (success or
/// failure) is sent on `status_tx`, followed by a UI wake.
pub fn export_image_cancellable(
    path: PathBuf,
    results: Vec<SiteFinderResult>,
    options: ImageExportOptions,
    status_tx: std::sync::mpsc::Sender<String>,
    wake: crate::jobs::Wake,
    control: crate::export_job::ExportControl,
) {
    std::thread::spawn(move || {
        let outcome = export_image_blocking(&path, &results, options, &status_tx, &wake, &control);
        let msg = match outcome {
            Ok(()) => format!("Image exported to {}", path.display()),
            Err(e) => format!("Image export failed: {e}"),
        };
        let _ = status_tx.send(msg);
        wake.notify();
    });
}

/// Desktop paint snapshots are shared cheaply; dialog, copying, rendering and
/// publication all occur on the worker.
pub fn export_image_snapshots_cancellable(
    base: Arc<crate::site_results::SiteResults>,
    overlays: Arc<crate::site_results::SiteResults>,
    options: ImageExportOptions,
    status_tx: std::sync::mpsc::Sender<String>,
    wake: crate::jobs::Wake,
    control: crate::export_job::ExportControl,
) {
    std::thread::spawn(move || {
        let outcome = (|| {
            control.check().map_err(anyhow::Error::msg)?;
            let Some(path) = rfd::FileDialog::new()
                .add_filter("PNG", &["png"])
                .set_file_name("site_finder.png")
                .save_file()
            else {
                anyhow::bail!("Export canceled.");
            };
            let results: Vec<_> = base.iter().chain(overlays.iter()).cloned().collect();
            export_image_blocking(&path, &results, options, &status_tx, &wake, &control)?;
            Ok::<_, anyhow::Error>(path)
        })();
        let message = match outcome {
            Ok(path) => format!("Image exported to {}", path.display()),
            Err(error) => format!("Image export failed: {error}"),
        };
        let _ = status_tx.send(message);
        wake.notify();
    });
}

/// The export body: size the canvas, fetch tiles, paint hexes, write the PNG. Runs on the
/// export worker; checks `control` between tiles, results, and pixel rows so cancel is prompt.
fn export_image_blocking(
    path: &Path,
    results: &(impl crate::site_results::SiteResultSource + ?Sized),
    options: ImageExportOptions,
    status_tx: &std::sync::mpsc::Sender<String>,
    wake: &crate::jobs::Wake,
    control: &crate::export_job::ExportControl,
) -> anyhow::Result<()> {
    let ImageExportOptions {
        opacity,
        blend_mode,
        map_zoom,
        base_map,
    } = options;
    let report = |msg: String| {
        let _ = status_tx.send(msg);
        wake.notify();
    };
    control.check().map_err(anyhow::Error::msg)?;
    if results.is_empty() {
        anyhow::bail!("no results to export");
    }

    // Result bounds with the same padding the live raster uses.
    let mut min_lat = f64::MAX;
    let mut max_lat = f64::MIN;
    let mut min_lon = f64::MAX;
    let mut max_lon = f64::MIN;
    for res in results.iter() {
        min_lat = min_lat.min(res.lat);
        max_lat = max_lat.max(res.lat);
        min_lon = min_lon.min(res.lon);
        max_lon = max_lon.max(res.lon);
    }
    let pad_lat = (max_lat - min_lat) * 0.05 + 0.01;
    let pad_lon = (max_lon - min_lon) * 0.05 + 0.01;
    min_lat -= pad_lat;
    max_lat += pad_lat;
    min_lon -= pad_lon;
    max_lon += pad_lon;

    // Pick the tile zoom: the current map zoom, stepped down until the whole
    // result set fits within MAX_IMAGE_DIM.
    let max_zoom = base_map.max_zoom() as i32;
    let mut z = (map_zoom.round() as i32).clamp(1, max_zoom);
    let (world_size, x_min, x_max, y_min, y_max) = loop {
        let world_size = 256.0 * 2.0f64.powi(z);
        let x_min = lon_to_world_x(min_lon, world_size);
        let x_max = lon_to_world_x(max_lon, world_size);
        let y_min = lat_to_world_y(max_lat, world_size); // north edge -> smaller y
        let y_max = lat_to_world_y(min_lat, world_size);
        let w = (x_max - x_min).abs().ceil() as usize;
        let h = (y_max - y_min).abs().ceil() as usize;
        if (w <= MAX_IMAGE_DIM && h <= MAX_IMAGE_DIM) || z <= 1 {
            break (world_size, x_min, x_max, y_min, y_max);
        }
        z -= 1;
    };
    if (map_zoom.round() as i32).clamp(1, max_zoom) != z {
        report(format!(
            "Result area too large for zoom {:.0}; exporting at zoom {z}",
            map_zoom.round()
        ));
    }

    // Integer canvas origin in world pixels, shared by the tile blit and the
    // hex painter so the two layers stay aligned.
    let x0 = x_min.floor();
    let y0 = y_min.floor();
    let width = ((x_max - x0).ceil() as usize).max(1);
    let height = ((y_max - y0).ceil() as usize).max(1);
    let mut canvas = image::RgbaImage::from_pixel(
        width as u32,
        height as u32,
        image::Rgba([230, 230, 230, 255]),
    );

    // Fetch the covering basemap tiles with a few parallel workers, then blit.
    let tx_min = (x_min / TILE_SIZE as f64).floor() as i64;
    let tx_max = ((x_max - 1.0) / TILE_SIZE as f64).floor() as i64;
    let ty_min = (y_min / TILE_SIZE as f64).floor() as i64;
    let ty_max = ((y_max - 1.0) / TILE_SIZE as f64).floor() as i64;
    let max_tile = (1i64 << z) - 1;
    let tiles: Vec<(i64, i64)> = (tx_min..=tx_max)
        .flat_map(|tx| (ty_min..=ty_max).map(move |ty| (tx, ty)))
        .filter(|&(tx, ty)| tx >= 0 && ty >= 0 && tx <= max_tile && ty <= max_tile)
        .collect();
    report(format!(
        "Exporting image: fetching {} map tiles at zoom {z}...",
        tiles.len()
    ));

    let done = Arc::new(AtomicUsize::new(0));
    let next = Arc::new(AtomicUsize::new(0));
    let total = tiles.len();
    let tiles = Arc::new(tiles);
    // OSM asks for restraint on parallel connections; four workers is plenty.
    let mut handles = Vec::new();
    for _ in 0..4usize.min(total.max(1)) {
        let tiles = tiles.clone();
        let next = next.clone();
        let done = done.clone();
        let progress_tx = status_tx.clone();
        let progress_wake = wake.clone();
        let control = control.clone();
        let handle = std::thread::spawn(move || -> Vec<((i64, i64), Option<image::RgbaImage>)> {
            let client = reqwest::blocking::Client::builder()
                .user_agent("ridgecast")
                .timeout(std::time::Duration::from_secs(15))
                .build();
            let Ok(client) = client else {
                return Vec::new();
            };
            let mut fetched = Vec::new();
            loop {
                if control.canceled()
                    || crate::engine::download_tracker::control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline
                {
                    break;
                }
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= tiles.len() {
                    break;
                }
                let (tx, ty) = tiles[i];
                let url = base_map.tile_url(z, tx, ty);
                let img = crate::basemap::fetch_tile_image(&client, &url);
                let completed = done.fetch_add(1, Ordering::Relaxed) + 1;
                if completed.is_multiple_of(20) {
                    let _ = progress_tx.send(format!(
                        "Exporting image: fetched {completed}/{total} tiles..."
                    ));
                    progress_wake.notify();
                }
                fetched.push(((tx, ty), img));
            }
            fetched
        });
        handles.push(handle);
    }
    for handle in handles {
        control.check().map_err(anyhow::Error::msg)?;
        for ((tx, ty), img) in handle.join().unwrap_or_default() {
            let Some(img) = img else { continue };
            let ox = tx * TILE_SIZE as i64 - x0 as i64;
            let oy = ty * TILE_SIZE as i64 - y0 as i64;
            for (px, py, pixel) in img.enumerate_pixels() {
                let cx = ox + px as i64;
                let cy = oy + py as i64;
                if cx >= 0 && cy >= 0 && (cx as usize) < width && (cy as usize) < height {
                    canvas.put_pixel(cx as u32, cy as u32, *pixel);
                }
            }
        }
    }

    report("Exporting image: rendering results...".to_string());

    // Paint the hexes exactly like the live heatmap: red -> yellow -> green
    // across the observed score range, alpha-blended at the overlay opacity.
    let mut max_score = f32::MIN;
    let mut min_score = f32::MAX;
    for res in results.iter() {
        max_score = max_score.max(res.score);
        min_score = min_score.min(res.score);
    }
    if max_score <= min_score {
        max_score = min_score + 1.0;
    }
    let alpha = opacity.clamp(0.0, 1.0);
    // Per-pixel hex owner (1-based paint index; 0 means no outline, e.g. hexes too small to
    // outline) consumed by `apply_single_hex_outlines_rgba`.
    let mut owners = vec![0u32; width * height];

    for (result_index, res) in results.iter().enumerate() {
        control.check().map_err(anyhow::Error::msg)?;
        let owner = u32::try_from(result_index + 1).unwrap_or(u32::MAX);
        let x = lon_to_world_x(res.lon, world_size);
        let y = lat_to_world_y(res.lat, world_size);
        let px_center = (x - x0).round() as isize;
        let py_center = (y - y0).round() as isize;

        // Web Mercator ground resolution: equatorial circumference / 256 px at zoom 0, scaled
        // by cos(lat) and halved per zoom level.
        let meters_per_pixel = 156543.03392 * res.lat.to_radians().cos() / 2.0f64.powi(z);
        let hex_radius = (res.resolution_m / meters_per_pixel) as f32;
        let radius = (hex_radius + 0.5).ceil() as isize;
        let outline_owner = if hex_radius >= MIN_SITE_HEX_GRID_RADIUS_PX {
            owner
        } else {
            0
        };

        let normalized = ((res.score - min_score) / (max_score - min_score)).clamp(0.0, 1.0);
        let (color_r, color_g) = if normalized < 0.5 {
            (255u8, (normalized * 2.0 * 255.0) as u8)
        } else {
            (((1.0 - normalized) * 2.0 * 255.0) as u8, 255u8)
        };

        for dy in -radius..=radius {
            control.check().map_err(anyhow::Error::msg)?;
            for dx in -radius..=radius {
                let Some((pixel_r, pixel_g, pixel_b)) =
                    site_hex_pixel_color(dx as f32, dy as f32, hex_radius, (color_r, color_g, 0))
                else {
                    continue;
                };
                let px = px_center + dx;
                let py = py_center + dy;
                if px < 0 || py < 0 || px as usize >= width || py as usize >= height {
                    continue;
                }
                owners[py as usize * width + px as usize] = outline_owner;
                let dst = canvas.get_pixel_mut(px as u32, py as u32);
                dst.0 = [
                    blend_site_overlay_channel(dst.0[0], pixel_r, alpha, blend_mode),
                    blend_site_overlay_channel(dst.0[1], pixel_g, alpha, blend_mode),
                    blend_site_overlay_channel(dst.0[2], pixel_b, alpha, blend_mode),
                    255,
                ];
            }
        }
    }

    // The heatmap has already been alpha-composited, so use the equivalent
    // opacity-weighted darkening for the exported outline (0.76 is the full-opacity darkening).
    let export_grid_scale = 1.0 - alpha * (1.0 - 0.76);
    apply_single_hex_outlines_rgba(canvas.as_mut(), &owners, width, height, export_grid_scale);

    paint_export_attribution(&mut canvas, base_map);

    control
        .publish(path, |temporary| {
            let file = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
            image::DynamicImage::ImageRgba8(canvas)
                .write_to(&mut control.writer(file), image::ImageFormat::Png)
                .map_err(|error| error.to_string())
        })
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Keep provider credit in the image when it is shared outside the application.
fn paint_export_attribution(canvas: &mut image::RgbaImage, base_map: crate::basemap::BaseMap) {
    let map_credit = match base_map {
        crate::basemap::BaseMap::None => "",
        crate::basemap::BaseMap::Road => "Map: © OpenStreetMap contributors",
        crate::basemap::BaseMap::Topographic => {
            "Map: © OpenStreetMap contributors / SRTM / OpenTopoMap (CC-BY-SA)"
        }
        crate::basemap::BaseMap::Satellite => "Map: Esri World Imagery",
    };
    let text = format!(
        "{map_credit}\nWater data: OpenFreeMap · © OpenMapTiles · © OpenStreetMap contributors\nopenfreemap.org · openmaptiles.org · openstreetmap.org/copyright"
    );
    let context = egui::Context::default();
    context.begin_pass(Default::default());
    let galley = context.fonts_mut(|fonts| {
        fonts.layout(
            text.clone(),
            egui::FontId::proportional(10.0),
            egui::Color32::BLACK,
            (canvas.width() as f32 - 8.0).max(1.0),
        )
    });
    let _ = context.end_pass();
    let top = (canvas.height() as f32 - galley.size().y - 4.0).max(0.0);
    for y in top.floor() as u32..canvas.height() {
        for x in 0..canvas.width() {
            canvas.put_pixel(x, y, image::Rgba([245, 245, 245, 255]));
        }
    }
    let shapes = vec![egui::epaint::ClippedShape {
        clip_rect: egui::Rect::EVERYTHING,
        shape: egui::Shape::galley(egui::pos2(4.0, top + 2.0), galley, egui::Color32::BLACK),
    }];
    let primitives = context.tessellate(shapes, 1.0);
    let atlas = context.fonts_mut(|fonts| fonts.image());
    let width = canvas.width() as usize;
    let height = canvas.height() as usize;
    for primitive in primitives {
        if let egui::epaint::Primitive::Mesh(mesh) = primitive.primitive {
            crate::app::coverage_export::draw_font_mesh(
                canvas.as_mut(),
                width,
                height,
                &mesh,
                &atlas,
            );
        }
    }
}

fn blend_site_overlay_channel(
    destination: u8,
    source: u8,
    alpha: f32,
    blend_mode: crate::display::OverlayBlendMode,
) -> u8 {
    let destination = destination as f32;
    let source = source as f32;
    let blended = match blend_mode {
        crate::display::OverlayBlendMode::Normal => source,
        crate::display::OverlayBlendMode::Multiply => destination * source / 255.0,
    };
    (destination * (1.0 - alpha) + blended * alpha).round() as u8
}

#[cfg(test)]
mod tests {
    use super::{apply_single_hex_outlines_rgba, blend_site_overlay_channel, site_hex_pixel_color};
    use std::sync::Arc;

    fn result(lat: f64, lon: f64, resolution_m: f64, score: f32) -> crate::jobs::SiteFinderResult {
        crate::jobs::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                diversity: None,
                evaluated_origin: Some(crate::engine::site_assumptions::EvaluatedSiteOrigin {
                    lat: lat + 0.001,
                    lon: lon + 0.002,
                    elevation_m: 123.0,
                    reference: crate::engine::site_assumptions::SiteOriginReference::Terrain,
                }),
            }),
            lat,
            lon,
            resolution_m,
            score,
            base_score: score + 2.0,
            count_good: 2,
            count_fair: 3,
            count_marg: 4,
            count_none: 5,
            count_unavailable: 6,
        }
    }
    fn export() -> super::SiteFinderExport {
        super::SiteFinderExport {
            version: 2,
            resolution_m: 100.0,
            results: Arc::new(crate::site_results::SiteResults::from(vec![result(
                47.0, -122.0, 100.0, 10.0,
            )])),
            overlay_results: Arc::new(crate::site_results::SiteResults::from(vec![result(
                47.01, -122.01, 50.0, 15.0,
            )])),
            assumptions: None,
            display_suppression: None,
        }
    }

    #[test]
    fn candidate_geojson_ranks_refinements_and_writes_longitude_first() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sites.geojson");
        let control = crate::export_job::ExportControl::default();
        assert_eq!(
            super::export_candidates(
                &export(),
                &super::CandidateExportScope::TopK(1),
                super::CandidateExportFormat::GeoJson,
                &path,
                &control
            )
            .unwrap(),
            1
        );
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let feature = &json["features"][0];
        assert_eq!(feature["properties"]["rank"], 1);
        assert_eq!(feature["properties"]["resolution_m"], 50.0);
        assert!((feature["geometry"]["coordinates"][0].as_f64().unwrap() + 122.008).abs() < 1e-10);
        assert!((feature["geometry"]["coordinates"][1].as_f64().unwrap() - 47.011).abs() < 1e-10);
        assert_eq!(feature["properties"]["raw_score"], 17.0);
    }

    #[test]
    fn selected_csv_preserves_rank_and_unknown_legacy_origins() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sites.csv");
        let control = crate::export_job::ExportControl::default();
        let mut value = export();
        Arc::make_mut(&mut Arc::make_mut(&mut value.results)[0].explanation).evaluated_origin =
            None;
        assert_eq!(
            super::export_candidates(
                &value,
                &super::CandidateExportScope::Selected(vec![(47.0, -122.0)]),
                super::CandidateExportFormat::Csv,
                &path,
                &control
            )
            .unwrap(),
            1
        );
        let csv = std::fs::read_to_string(path).unwrap();
        assert!(
            csv.lines()
                .nth(1)
                .unwrap()
                .starts_with("2,10,12,2,3,4,5,6,100,47,-122,")
        );
        assert!(csv.contains("unknown"));
        assert_eq!(super::csv_quote("a,\"b\"\nc"), "\"a,\"\"b\"\"\nc\"");
    }

    #[test]
    fn exact_selection_exports_one_refinement_tier_and_preserves_rank() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.geojson");
        let mut value = export();
        let refined = result(47.0, -122.0, 50.0, 20.0);
        value.overlay_results = Arc::new(crate::site_results::SiteResults::from(vec![refined]));
        let selected = &value.results[0];
        assert_eq!(
            super::export_candidates(
                &value,
                &super::CandidateExportScope::ExactCandidates(vec![[
                    selected.lat.to_bits(),
                    selected.lon.to_bits(),
                    selected.resolution_m.to_bits()
                ]]),
                super::CandidateExportFormat::GeoJson,
                &path,
                &Default::default()
            )
            .unwrap(),
            1
        );
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(json["features"].as_array().unwrap().len(), 1);
        assert_eq!(json["features"][0]["properties"]["rank"], 2);
        assert_eq!(json["features"][0]["properties"]["resolution_m"], 100.0);
    }

    #[test]
    fn legacy_import_keeps_unknown_inputs_and_reconstructs_raw_scores() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.json");
        std::fs::write(&path,r#"{"version":1,"resolution_m":100.0,"results":[{"lat":47.0,"lon":-122.0,"score":5,"count_good":1,"count_fair":0,"count_marg":0,"count_none":0,"resolution_m":100.0}]}"#).unwrap();
        let value = super::load_results_json(&path).unwrap();
        assert!(value.assumptions.is_none());
        assert!(value.results[0].evaluated_origin.is_none());
        assert_eq!(value.results[0].base_score, 5.0);
        let mut bad = export();
        Arc::make_mut(&mut bad.results)[0].lon = 500.0;
        assert!(bad.validate().is_err());
        bad = export();
        bad.version = 99;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn canceled_candidate_export_keeps_previous_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sites.csv");
        std::fs::write(&path, b"previous").unwrap();
        let control = crate::export_job::ExportControl::default();
        control.cancel();
        assert!(
            super::export_candidates(
                &export(),
                &super::CandidateExportScope::Full,
                super::CandidateExportFormat::Csv,
                &path,
                &control
            )
            .is_err()
        );
        assert_eq!(std::fs::read(path).unwrap(), b"previous");
    }

    #[test]
    fn completed_snapshot_round_trips_independently_of_later_control_edits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut controls = crate::engine::site_assumptions::test_snapshot();
        let mut value = export();
        value.assumptions = Some(controls.clone());
        value.display_suppression = Some(super::SiteScoreDisplay {
            radius: 0,
            jealousy: 0.0,
        });
        // These mutable controls are never referenced by the completed artifact.
        controls.radio.receiver.rx_sensitivity_dbm = -75.0;
        controls.resolution_m = 20.0;
        controls.cluster_radius = 1;
        value.save_cancellable(&path, &Default::default()).unwrap();
        let loaded = super::load_results_json(&path).unwrap();
        assert_eq!(loaded.assumptions, value.assumptions);
        assert_ne!(loaded.assumptions.unwrap(), controls);
        assert_eq!(loaded.resolution_m, 100.0);
        assert_eq!(loaded.overlay_results[0].resolution_m, 50.0);
        assert_eq!(loaded.display_suppression, value.display_suppression);
        assert_eq!(
            loaded.results[0].evaluated_origin,
            value.results[0].evaluated_origin
        );
        assert_eq!(loaded.results[0].score, value.results[0].score);
    }

    #[test]
    fn saved_scan_model_and_refinement_inputs_survive_export_import() {
        let directory = tempfile::tempdir().unwrap();
        for backend in ["cpu", "gpu", "fast_cpu_gpu_v1"] {
            let mut value = export();
            let mut saved = crate::engine::site_assumptions::test_snapshot();
            saved.backend = backend.into();
            saved.radio.receiver.rx_sensitivity_dbm = -87.0;
            saved.range_m = 12_345.0;
            saved.thresholds_db = [22.0, 11.0, 1.0];
            saved.refinement_depth = 2;
            let mode = saved.scan_mode().unwrap();
            value.assumptions = Some(saved.clone());
            let path = directory.path().join(format!("{backend}.json"));
            value.save_cancellable(&path, &Default::default()).unwrap();
            let loaded = super::load_results_json(&path).unwrap();
            let captured = loaded.assumptions.unwrap();
            assert_eq!(captured.scan_mode().unwrap(), mode);
            assert_eq!(captured.backend, backend);
            assert_eq!(captured, saved);
        }
    }

    #[test]
    fn negative_and_tied_candidate_scores_have_stable_global_ranks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ties.geojson");
        let mut value = export();
        value.results = Arc::new(crate::site_results::SiteResults::from(vec![
            result(47.02, -122.0, 100.0, -3.0),
            result(47.01, -122.0, 100.0, -3.0),
        ]));
        value.overlay_results = Arc::new(crate::site_results::SiteResults::from(vec![
            result(47.01, -122.0, 50.0, -3.0),
            result(47.03, -122.0, 25.0, -5.0),
        ]));
        super::export_candidates(
            &value,
            &super::CandidateExportScope::Full,
            super::CandidateExportFormat::GeoJson,
            &path,
            &Default::default(),
        )
        .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let features = json["features"].as_array().unwrap();
        assert_eq!(features.len(), 4);
        assert_eq!(features[0]["properties"]["resolution_m"], 50.0);
        assert_eq!(features[1]["properties"]["resolution_m"], 100.0);
        assert_eq!(features[2]["properties"]["rank"], 3);
        assert_eq!(features[3]["properties"]["score"], -5.0);
    }

    #[test]
    fn site_hex_pixel_color_includes_overlap_without_adding_an_outline() {
        let fill = (200, 120, 40);
        assert_eq!(site_hex_pixel_color(0.0, 0.0, 10.0, fill), Some(fill));
        assert_eq!(site_hex_pixel_color(0.0, 10.0, 10.0, fill), Some(fill));
        assert_eq!(site_hex_pixel_color(0.0, 11.0, 10.0, fill), None);
    }

    #[test]
    fn adjacent_hexes_share_one_outline() {
        let width = 6;
        let height = 3;
        let mut pixels = vec![200u8; width * height * 4];
        let mut owners = vec![1u32; width * height];
        for y in 0..height {
            for x in 3..width {
                owners[y * width + x] = 2;
            }
        }

        apply_single_hex_outlines_rgba(&mut pixels, &owners, width, height, 0.75);

        let left_of_boundary = (width + 2) * 4;
        let right_of_boundary = (width + 3) * 4;
        assert_eq!(pixels[left_of_boundary], 200);
        assert_eq!(pixels[right_of_boundary], 150);
    }

    #[test]
    fn site_overlay_blend_modes_match_source_over_and_multiply_math() {
        use crate::display::OverlayBlendMode;

        assert_eq!(
            blend_site_overlay_channel(100, 200, 0.5, OverlayBlendMode::Normal),
            150
        );
        assert_eq!(
            blend_site_overlay_channel(100, 200, 0.5, OverlayBlendMode::Multiply),
            89
        );
    }
}
