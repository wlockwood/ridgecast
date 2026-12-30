//! GIS Export Engine supporting KML/KMZ, GeoJSON, and multi-mode GeoTIFF rasters.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::graph::models::{DirectedLink, NodeId, NodeProfile};
use crate::jobs::HexCell;
use crate::vector_layers::{VectorGeometry, VectorOverlay};

/// GeoTIFF raster value encoding options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GeoTiffRasterMode {
    /// Render color category RGBA channels matching the on-screen map view.
    #[default]
    ColorCategories,
    /// Store retained fade margins as 32-bit floats (legacy serialized name).
    SnrDb,
    /// Retained for older requests. Absolute received power is unavailable.
    RxPowerDbm,
}

impl GeoTiffRasterMode {
    pub const SUPPORTED: [Self; 2] = [Self::ColorCategories, Self::SnrDb];

    pub fn label(self) -> &'static str {
        match self {
            Self::ColorCategories => "Color Categories (Default)",
            Self::SnrDb => "Fade Margin (dB)",
            Self::RxPowerDbm => "Receive Power (dBm; unavailable)",
        }
    }
}

/// Configuration options for GIS multi-format batch export.
#[derive(Debug, Clone)]
pub struct GisExportOptions {
    pub export_kml: bool,
    pub export_kmz: bool,
    pub export_geojson: bool,
    pub export_geotiff: bool,
    pub geotiff_mode: GeoTiffRasterMode,
    /// Write the enabled custom vector reference overlays alongside the network.
    pub export_vector_layers: bool,
    /// Narrow the exported nodes and links to the current map selection.
    pub selection_only: bool,
    pub output_dir: PathBuf,
    pub base_filename: String,
}

impl Default for GisExportOptions {
    fn default() -> Self {
        Self {
            export_kml: false,
            export_kmz: true,
            export_geojson: true,
            export_geotiff: true,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            export_vector_layers: false,
            selection_only: false,
            output_dir: PathBuf::from("."),
            base_filename: String::from("ridgecast_export"),
        }
    }
}

impl GisExportOptions {
    pub fn unavailable_reason(&self, has_coverage: bool) -> Option<&'static str> {
        if self.export_kml
            || self.export_kmz
            || self.export_geojson
            || self.writes_geotiff(has_coverage)
        {
            None
        } else if self.export_geotiff {
            Some("GeoTIFF needs coverage cells. Calculate coverage or select a topology format.")
        } else {
            Some("Select at least one export format.")
        }
    }

    fn writes_geotiff(&self, has_coverage: bool) -> bool {
        self.export_geotiff && has_coverage
    }
}

/// RF parameters of a node, already resolved against its system profile, for
/// embedding as attributes in KML and GeoJSON exports.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeRfAttributes {
    pub tx_power_dbm: f64,
    pub antenna_gain_dbi: f64,
    pub antenna_height_m: f64,
}

/// Snapshot of everything an export run reads out of the project.
///
/// Gathered on the UI thread and owned outright so the writing itself can be
/// handed to a worker without borrowing app state.
#[derive(Clone, Default)]
pub struct GisExportData {
    pub nodes: Vec<NodeProfile>,
    pub links: Vec<DirectedLink>,
    pub coverage: Vec<HexCell>,
    pub vector_overlays: Vec<VectorOverlay>,
    /// Nodes currently selected on the map; consulted only when
    /// [`GisExportOptions::selection_only`] is set.
    pub selected_node_ids: HashSet<NodeId>,
    pub node_rf: HashMap<NodeId, NodeRfAttributes>,
    pub frequency_mhz: f64,
}

/// The features one export actually writes, after the selection-only and
/// vector-layer options have been applied.
pub struct GisExportScope<'a> {
    pub nodes: Vec<&'a NodeProfile>,
    pub links: Vec<&'a DirectedLink>,
    pub coverage: &'a [HexCell],
    pub vector_overlays: Vec<&'a VectorOverlay>,
    pub node_rf: &'a HashMap<NodeId, NodeRfAttributes>,
    pub frequency_mhz: f64,
    pub control: crate::export_job::ExportControl,
}

impl<'a> GisExportScope<'a> {
    /// Narrow `data` down to what `opts` asks for. A link survives only when
    /// both of its endpoints do, so no exported line dangles off a node that
    /// was filtered away.
    pub fn new(data: &'a GisExportData, opts: &GisExportOptions) -> Self {
        let keep_node = |id: NodeId| !opts.selection_only || data.selected_node_ids.contains(&id);

        let nodes: Vec<&NodeProfile> = data.nodes.iter().filter(|n| keep_node(n.id)).collect();
        let links: Vec<&DirectedLink> = data
            .links
            .iter()
            .filter(|l| keep_node(l.source_id) && keep_node(l.target_id))
            .collect();

        let vector_overlays = if opts.export_vector_layers {
            data.vector_overlays.iter().filter(|o| o.enabled).collect()
        } else {
            Vec::new()
        };

        Self {
            nodes,
            links,
            coverage: &data.coverage,
            vector_overlays,
            node_rf: &data.node_rf,
            frequency_mhz: data.frequency_mhz,
            control: Default::default(),
        }
    }

    /// In-scope nodes by id, for resolving a link's endpoints; a link whose endpoint is
    /// absent is skipped by the writers.
    fn node_map(&self) -> HashMap<NodeId, &'a NodeProfile> {
        self.nodes.iter().map(|n| (n.id, *n)).collect()
    }

    /// Zeroed attributes when the node has none recorded.
    fn rf_for(&self, id: NodeId) -> NodeRfAttributes {
        self.node_rf.get(&id).copied().unwrap_or_default()
    }
}

/// Result of a GIS batch export operation.
#[derive(Debug, Clone)]
pub struct GisExportResult {
    pub created_files: Vec<PathBuf>,
    pub skipped_formats: Vec<&'static str>,
}

/// The paths an export would write, before it writes them.
///
/// Declared here, beside the writers, because the naming is not guessable from
/// `base_filename` alone: GeoJSON and GeoTIFF gain a `_coverage` or `_network`
/// suffix, and a GeoTIFF brings a world file. A caller checking whether an export
/// would overwrite something has to know the real names, and a second copy of
/// this list is how that check silently stops matching.
///
/// `has_coverage` and `has_vector_overlays` mirror the conditions in
/// [`export_gis_data`]: those outputs are skipped when there is nothing to put in
/// them.
pub fn planned_paths(
    opts: &GisExportOptions,
    has_coverage: bool,
    has_vector_overlays: bool,
) -> Vec<PathBuf> {
    let stem = &opts.base_filename;
    let mut paths = Vec::new();
    if opts.export_kml {
        paths.push(opts.output_dir.join(format!("{stem}.kml")));
    }
    if opts.export_kmz {
        paths.push(opts.output_dir.join(format!("{stem}.kmz")));
    }
    paths.extend(coverage_paths(
        &opts.output_dir,
        stem,
        opts.export_geojson,
        opts.writes_geotiff(has_coverage),
    ));
    if opts.export_geojson {
        paths.push(opts.output_dir.join(format!("{stem}_network.geojson")));
        if has_vector_overlays {
            paths.push(opts.output_dir.join(format!("{stem}_layers.geojson")));
        }
    }
    paths
}

/// Writes poorly served cells as a GeoJSON layer: an inverted coverage map.
///
/// A coverage layer shows where a network reaches. This shows where it does not,
/// which is the layer someone wants when the question is what to fix rather than
/// what exists. Each polygon carries the weak spot it belongs to, so a map and
/// the accompanying report agree about which spot is which.
///
/// `gap_rank` pairs with the rank in the gap report. Cells with no prediction are
/// not written: unknown ground is not a hole, and drawing it as one would show a
/// problem that may not exist.
pub fn export_gap_geojson(
    cells: &[(usize, &HexCell)],
    threshold_db: f64,
    path: &Path,
) -> Result<(), String> {
    let mut features = Vec::with_capacity(cells.len());
    for (gap_rank, cell) in cells {
        if cell.polygon.len() < 3 || cell.unavailable_offline {
            continue;
        }
        let mut ring: Vec<serde_json::Value> = cell
            .polygon
            .iter()
            .filter(|(lat, lon)| lat.is_finite() && lon.is_finite())
            .map(|(lat, lon)| serde_json::json!([lon, lat]))
            .collect();
        if ring.len() < 3 {
            continue;
        }
        // GeoJSON rings close on themselves.
        ring.push(ring[0].clone());

        features.push(serde_json::json!({
            "type": "Feature",
            "geometry": { "type": "Polygon", "coordinates": [ring] },
            "properties": {
                "gap_rank": gap_rank,
                "fade_margin_db": cell.snr_db,
                "shortfall_db": threshold_db - cell.snr_db,
                "status": "below_threshold",
            }
        }));
    }

    let root = serde_json::json!({
        "type": "FeatureCollection",
        "features": features,
        "properties": { "threshold_db": threshold_db },
    });
    let json = serde_json::to_string_pretty(&root)
        .map_err(|error| format!("Failed to serialize gap GeoJSON: {error}"))?;
    let mut file = File::create(path)
        .map_err(|error| format!("Failed to create gap GeoJSON file: {error}"))?;
    file.write_all(json.as_bytes())
        .map_err(|error| format!("Failed to write gap GeoJSON file: {error}"))?;
    Ok(())
}

/// The paths the coverage layers alone would be written to.
///
/// Shared with [`planned_paths`] so a coverage-only export and a full one agree
/// on where the same content lands. A GeoTIFF brings a world file beside it.
pub fn coverage_paths(output_dir: &Path, stem: &str, geojson: bool, geotiff: bool) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if geojson {
        paths.push(output_dir.join(format!("{stem}_coverage.geojson")));
    }
    if geotiff {
        paths.push(output_dir.join(format!("{stem}_coverage.tif")));
        paths.push(output_dir.join(format!("{stem}_coverage.tfw")));
    }
    paths
}

/// Execute a GIS batch export. Intended to run on a background thread.
/// Not cancelable; see [`export_gis_data_cancellable`].
pub fn export_gis_data(
    data: &GisExportData,
    opts: &GisExportOptions,
) -> Result<GisExportResult, String> {
    export_gis_data_cancellable(data, opts, &crate::export_job::ExportControl::default())
}

/// Runs the export in two phases so a cancel or failure never leaves a half-written
/// set: every file is first written into a hidden temp directory inside
/// `output_dir`, then each is published over its destination. Any earlier file is
/// backed up first and restored if a later publish fails or is canceled. Blocking
/// file I/O; worker thread only.
pub fn export_gis_data_cancellable(
    data: &GisExportData,
    opts: &GisExportOptions,
    control: &crate::export_job::ExportControl,
) -> Result<GisExportResult, String> {
    control.check()?;
    let has_coverage = !data.coverage.is_empty();
    if let Some(reason) = opts.unavailable_reason(has_coverage) {
        return Err(reason.into());
    }
    if opts.base_filename.is_empty()
        || opts.base_filename.contains(['/', '\\', ':'])
        || opts.base_filename == "."
        || opts.base_filename == ".."
    {
        return Err("Choose a base filename without directories.".into());
    }
    std::fs::create_dir_all(&opts.output_dir).map_err(|error| error.to_string())?;
    let stage = tempfile::Builder::new()
        .prefix(".ridgecast-gis-")
        .tempdir_in(&opts.output_dir)
        .map_err(|error| error.to_string())?;
    let mut staged_options = opts.clone();
    staged_options.output_dir = stage.path().to_path_buf();
    let staged_files = export_gis_data_staged(data, &staged_options, control)?;
    control.check()?;
    let mut created_files = Vec::new();
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    // All writers have finished before any destination is published. Canceling
    // acquisition/raster/encoding leaves every previous destination intact.
    let publication = (|| {
        for (index, path) in staged_files.into_iter().enumerate() {
            let destination = opts
                .output_dir
                .join(path.file_name().ok_or("Invalid export filename")?);
            let backup = if destination.exists() {
                let backup = stage.path().join(format!("backup-{index}"));
                let input = File::open(&destination).map_err(|error| error.to_string())?;
                let output = File::create(&backup).map_err(|error| error.to_string())?;
                std::io::copy(
                    &mut std::io::BufReader::new(input),
                    &mut control.writer(output),
                )
                .map_err(|error| error.to_string())?;
                Some(backup)
            } else {
                None
            };
            backups.push((destination.clone(), backup));
            control.publish(&destination, |temporary| {
                let input = std::fs::File::open(&path).map_err(|error| error.to_string())?;
                let output = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
                std::io::copy(
                    &mut std::io::BufReader::new(input),
                    &mut control.writer(output),
                )
                .map_err(|error| error.to_string())?;
                Ok(())
            })?;
            created_files.push(destination);
        }
        control.check()
    })();
    if let Err(error) = publication {
        let mut recovery_errors = Vec::new();
        for (destination, backup) in backups.into_iter().rev() {
            let recovered = if let Some(backup) = backup {
                crate::export_job::ExportControl::default().publish(&destination, |temporary| {
                    std::fs::copy(backup, temporary)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                })
            } else if destination.exists() {
                std::fs::remove_file(&destination).map_err(|error| error.to_string())
            } else {
                Ok(())
            };
            if let Err(recovery) = recovered {
                recovery_errors.push(recovery);
            }
        }
        return Err(if recovery_errors.is_empty() {
            error
        } else {
            format!(
                "{error} Previous-output recovery failed: {}",
                recovery_errors.join("; ")
            )
        });
    }
    let mut skipped_formats = Vec::new();
    if opts.export_geotiff && !opts.writes_geotiff(has_coverage) {
        skipped_formats.push("GeoTIFF (no coverage cells)");
    }
    Ok(GisExportResult {
        created_files,
        skipped_formats,
    })
}

/// Writes every enabled output into `opts.output_dir` (the staging directory) and
/// returns the paths. GeoTIFF and its world file are skipped when there is no coverage.
fn export_gis_data_staged(
    data: &GisExportData,
    opts: &GisExportOptions,
    control: &crate::export_job::ExportControl,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(&opts.output_dir)
        .map_err(|e| format!("Failed to create output directory: {e}"))?;

    control.check()?;
    let mut scope = GisExportScope::new(data, opts);
    scope.control = control.clone();
    let mut created_files = Vec::new();

    control.check()?;
    if opts.export_kml {
        let path = opts.output_dir.join(format!("{}.kml", opts.base_filename));
        export_kml(&scope, &path)?;
        created_files.push(path);
    }

    control.check()?;
    if opts.export_kmz {
        let path = opts.output_dir.join(format!("{}.kmz", opts.base_filename));
        export_kmz(&scope, &path)?;
        created_files.push(path);
    }

    control.check()?;
    if opts.export_geojson {
        let path = opts
            .output_dir
            .join(format!("{}_coverage.geojson", opts.base_filename));
        export_coverage_geojson_cancellable(scope.coverage, &path, control)?;
        created_files.push(path);

        let path_net = opts
            .output_dir
            .join(format!("{}_network.geojson", opts.base_filename));
        export_network_geojson(&scope, &path_net)?;
        created_files.push(path_net);

        if !scope.vector_overlays.is_empty() {
            let path_layers = opts
                .output_dir
                .join(format!("{}_layers.geojson", opts.base_filename));
            export_vector_layers_geojson_cancellable(
                &scope.vector_overlays,
                &path_layers,
                control,
            )?;
            created_files.push(path_layers);
        }
    }

    control.check()?;
    if opts.writes_geotiff(!scope.coverage.is_empty()) {
        let path = opts
            .output_dir
            .join(format!("{}_coverage.tif", opts.base_filename));
        let world_file =
            export_coverage_geotiff_cancellable(scope.coverage, &path, opts.geotiff_mode, control)?;
        created_files.push(path);
        created_files.push(world_file);
    }

    Ok(created_files)
}

// ---------------------------------------------------------------------------
// KML / KMZ Exporters
// ---------------------------------------------------------------------------

/// Writes the scope as plain KML. Honors `scope.control` cancellation.
pub fn export_kml(scope: &GisExportScope, path: &Path) -> Result<(), String> {
    let kml_content = generate_kml_string(scope);
    scope.control.check()?;
    let mut file = File::create(path).map_err(|e| format!("Failed to create KML file: {e}"))?;
    file.write_all(kml_content.as_bytes())
        .map_err(|e| format!("Failed to write KML file: {e}"))?;
    Ok(())
}

/// Writes the same KML as `export_kml`, zipped as `doc.kml` (the entry name Google
/// Earth looks for).
pub fn export_kmz(scope: &GisExportScope, path: &Path) -> Result<(), String> {
    let kml_content = generate_kml_string(scope);
    let file = File::create(path).map_err(|e| format!("Failed to create KMZ archive: {e}"))?;
    let mut zip = zip::ZipWriter::new(file);

    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    zip.start_file("doc.kml", options)
        .map_err(|e| format!("Failed to start KMZ entry: {e}"))?;
    zip.write_all(kml_content.as_bytes())
        .map_err(|e| format!("Failed to write KMZ data: {e}"))?;
    zip.finish()
        .map_err(|e| format!("Failed to finalize KMZ zip: {e}"))?;
    Ok(())
}

/// SNR quality bands used to color exported links. Google Earth reads colors
/// as `aabbggrr`, not `rrggbb`.
const LINK_QUALITY_STYLES: [(&str, &str, f64); 4] = [
    ("linkStrong", "ff00ff00", 25.0),
    ("linkGood", "ff00d080", 15.0),
    ("linkMarginal", "ff00d0ff", 5.0),
    ("linkWeak", "ff0000ff", f64::NEG_INFINITY),
];

/// KML style id matching a link's SNR quality band. A non-finite SNR falls
/// through to the weakest band rather than being colored optimistically.
fn link_quality_style_id(snr_db: f64) -> &'static str {
    LINK_QUALITY_STYLES
        .iter()
        .find(|(_, _, threshold)| snr_db >= *threshold)
        .map(|(id, _, _)| *id)
        .unwrap_or("linkWeak")
}

/// Emit one `<Data>` entry of a KML `<ExtendedData>` block.
fn push_kml_data(xml: &mut String, indent: &str, name: &str, value: impl std::fmt::Display) {
    xml.push_str(&format!(
        "{indent}<Data name=\"{}\"><value>{}</value></Data>\n",
        escape_xml(name),
        escape_xml(&value.to_string())
    ));
}

/// Convert an RGBA color into the `aabbggrr` byte order KML expects.
fn kml_color_abgr(rgba: [u8; 4]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        rgba[3], rgba[2], rgba[1], rgba[0]
    )
}

/// Builds the whole KML document in memory. Nodes with non-finite coordinates and
/// links with an endpoint outside the scope are skipped; cancellation truncates the
/// output, so callers must re-check the control before writing it.
fn generate_kml_string(scope: &GisExportScope) -> String {
    let mut xml = String::with_capacity(16_000);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<kml xmlns=\"http://www.opengis.net/kml/2.2\">\n");
    xml.push_str("<Document>\n");
    xml.push_str("  <name>RidgeCast RF Export</name>\n");

    // Define Styles
    xml.push_str("  <Style id=\"nodeStyle\">\n");
    xml.push_str("    <IconStyle><scale>1.1</scale></IconStyle>\n");
    xml.push_str("  </Style>\n");
    for (id, color, _) in LINK_QUALITY_STYLES {
        xml.push_str(&format!("  <Style id=\"{id}\">\n"));
        xml.push_str(&format!(
            "    <LineStyle><color>{color}</color><width>2.5</width></LineStyle>\n"
        ));
        xml.push_str("  </Style>\n");
    }

    // Folder: Network Nodes
    xml.push_str("  <Folder>\n    <name>Network Nodes</name>\n");
    for node in &scope.nodes {
        if scope.control.canceled() {
            break;
        }
        if node.lat.is_finite() && node.lon.is_finite() {
            let rf = scope.rf_for(node.id);
            xml.push_str("    <Placemark>\n");
            xml.push_str(&format!("      <name>{}</name>\n", escape_xml(&node.name)));
            xml.push_str("      <styleUrl>#nodeStyle</styleUrl>\n");
            xml.push_str("      <ExtendedData>\n");
            push_kml_data(
                &mut xml,
                "        ",
                "tx_power_dbm",
                format!("{:.2}", rf.tx_power_dbm),
            );
            push_kml_data(
                &mut xml,
                "        ",
                "gain_dbi",
                format!("{:.2}", rf.antenna_gain_dbi),
            );
            push_kml_data(
                &mut xml,
                "        ",
                "height_m",
                format!("{:.2}", rf.antenna_height_m),
            );
            push_kml_data(&mut xml, "        ", "lat", format!("{:.6}", node.lat));
            push_kml_data(&mut xml, "        ", "lon", format!("{:.6}", node.lon));
            push_kml_data(
                &mut xml,
                "        ",
                "freq_mhz",
                format!("{:.4}", scope.frequency_mhz),
            );
            xml.push_str("      </ExtendedData>\n");
            xml.push_str("      <Point>\n");
            xml.push_str(&format!(
                "        <coordinates>{:.6},{:.6},0</coordinates>\n",
                node.lon, node.lat
            ));
            xml.push_str("      </Point>\n");
            xml.push_str("    </Placemark>\n");
        }
    }
    xml.push_str("  </Folder>\n");

    // Folder: Links
    xml.push_str("  <Folder>\n    <name>Network Links</name>\n");
    let node_map = scope.node_map();
    for link in &scope.links {
        if scope.control.canceled() {
            break;
        }
        if let (Some(src), Some(dst)) =
            (node_map.get(&link.source_id), node_map.get(&link.target_id))
            && src.lat.is_finite()
            && src.lon.is_finite()
            && dst.lat.is_finite()
            && dst.lon.is_finite()
        {
            let distance_m =
                crate::engine::terrain::haversine_distance_m(src.lat, src.lon, dst.lat, dst.lon);
            xml.push_str("    <Placemark>\n");
            xml.push_str(&format!(
                "      <name>{} - {} ({:.1} dB)</name>\n",
                escape_xml(&src.name),
                escape_xml(&dst.name),
                link.snr_db
            ));
            xml.push_str(&format!(
                "      <styleUrl>#{}</styleUrl>\n",
                link_quality_style_id(link.snr_db)
            ));
            xml.push_str("      <ExtendedData>\n");
            push_kml_data(
                &mut xml,
                "        ",
                "path_loss_db",
                format!("{:.2}", link.path_loss_db),
            );
            push_kml_data(
                &mut xml,
                "        ",
                "snr_db",
                format!("{:.2}", link.snr_db),
            );
            push_kml_data(
                &mut xml,
                "        ",
                "rsl_dbm",
                format!("{:.2}", link.rsl_dbm),
            );
            push_kml_data(
                &mut xml,
                "        ",
                "distance_m",
                format!("{:.1}", distance_m),
            );
            xml.push_str("      </ExtendedData>\n");
            xml.push_str("      <LineString>\n");
            xml.push_str(&format!(
                "        <coordinates>{:.6},{:.6},0 {:.6},{:.6},0</coordinates>\n",
                src.lon, src.lat, dst.lon, dst.lat
            ));
            xml.push_str("      </LineString>\n");
            xml.push_str("    </Placemark>\n");
        }
    }
    xml.push_str("  </Folder>\n");

    push_vector_overlay_folder(&mut xml, &scope.vector_overlays);

    // Folder: Coverage Overlay
    let coverage = scope.coverage;
    if !coverage.is_empty() {
        xml.push_str("  <Folder>\n    <name>Coverage Overlay</name>\n");
        for (idx, cell) in coverage.iter().enumerate() {
            if cell.polygon.is_empty() {
                continue;
            }
            let color_abgr = format!(
                "{:02x}{:02x}{:02x}{:02x}",
                cell.color_rgba.3, cell.color_rgba.2, cell.color_rgba.1, cell.color_rgba.0
            );
            xml.push_str("    <Placemark>\n");
            let name = if cell.unavailable_offline {
                format!("Hex Cell {} (terrain unavailable)", idx + 1)
            } else {
                format!("Hex Cell {}", idx + 1)
            };
            xml.push_str(&format!("      <name>{name}</name>\n"));
            xml.push_str("      <Style><PolyStyle>\n");
            xml.push_str(&format!("        <color>{}</color>\n", color_abgr));
            xml.push_str("        <outline>0</outline>\n");
            xml.push_str("      </PolyStyle></Style>\n");
            xml.push_str("      <Polygon>\n");
            xml.push_str("        <outerBoundaryIs><LinearRing><coordinates>\n");

            for &(lat, lon) in &cell.polygon {
                if lat.is_finite() && lon.is_finite() {
                    xml.push_str(&format!("          {:.6},{:.6},0\n", lon, lat));
                }
            }
            if let Some(&(first_lat, first_lon)) = cell.polygon.first()
                && first_lat.is_finite()
                && first_lon.is_finite()
            {
                xml.push_str(&format!("          {:.6},{:.6},0\n", first_lon, first_lat));
            }

            xml.push_str("        </coordinates></LinearRing></outerBoundaryIs>\n");
            xml.push_str("      </Polygon>\n");
            xml.push_str("    </Placemark>\n");
        }
        xml.push_str("  </Folder>\n");
    }

    xml.push_str("</Document>\n</kml>\n");
    xml
}

/// Write the enabled custom vector reference overlays into their own KML
/// folder, one sub-folder per layer, keeping each layer's on-screen styling.
fn push_vector_overlay_folder(xml: &mut String, overlays: &[&VectorOverlay]) {
    if overlays.is_empty() {
        return;
    }

    xml.push_str("  <Folder>\n    <name>Vector Overlays</name>\n");
    for (layer_idx, layer) in overlays.iter().enumerate() {
        let style_id = format!("vectorLayer{layer_idx}");
        xml.push_str(&format!("    <Style id=\"{style_id}\">\n"));
        xml.push_str(&format!(
            "      <LineStyle><color>{}</color><width>{:.1}</width></LineStyle>\n",
            kml_color_abgr(layer.stroke_color),
            layer.stroke_width.max(0.1)
        ));
        xml.push_str(&format!(
            "      <PolyStyle><color>{}</color></PolyStyle>\n",
            kml_color_abgr(layer.fill_color)
        ));
        xml.push_str("    </Style>\n");

        xml.push_str("    <Folder>\n");
        xml.push_str(&format!("      <name>{}</name>\n", escape_xml(&layer.name)));
        for (feature_idx, feature) in layer.features.iter().enumerate() {
            let name = feature
                .name
                .clone()
                .unwrap_or_else(|| format!("Feature {}", feature_idx + 1));
            xml.push_str("      <Placemark>\n");
            xml.push_str(&format!("        <name>{}</name>\n", escape_xml(&name)));
            xml.push_str(&format!("        <styleUrl>#{style_id}</styleUrl>\n"));
            match &feature.geometry {
                VectorGeometry::Point { lat, lon } => {
                    xml.push_str("        <Point>\n");
                    xml.push_str(&format!(
                        "          <coordinates>{lon:.6},{lat:.6},0</coordinates>\n"
                    ));
                    xml.push_str("        </Point>\n");
                }
                VectorGeometry::LineString { points } => {
                    xml.push_str("        <LineString>\n          <coordinates>\n");
                    push_kml_coordinate_list(xml, "            ", points, false);
                    xml.push_str("          </coordinates>\n        </LineString>\n");
                }
                VectorGeometry::Polygon {
                    exterior,
                    interiors,
                } => {
                    xml.push_str("        <Polygon>\n");
                    xml.push_str("          <outerBoundaryIs><LinearRing><coordinates>\n");
                    push_kml_coordinate_list(xml, "            ", exterior, true);
                    xml.push_str("          </coordinates></LinearRing></outerBoundaryIs>\n");
                    for hole in interiors {
                        xml.push_str("          <innerBoundaryIs><LinearRing><coordinates>\n");
                        push_kml_coordinate_list(xml, "            ", hole, true);
                        xml.push_str("          </coordinates></LinearRing></innerBoundaryIs>\n");
                    }
                    xml.push_str("        </Polygon>\n");
                }
            }
            xml.push_str("      </Placemark>\n");
        }
        xml.push_str("    </Folder>\n");
    }
    xml.push_str("  </Folder>\n");
}

/// Emit `(lat, lon)` pairs as KML `lon,lat,0` triples, optionally repeating the
/// first point so a ring closes.
fn push_kml_coordinate_list(xml: &mut String, indent: &str, points: &[(f64, f64)], close: bool) {
    for &(lat, lon) in points {
        if lat.is_finite() && lon.is_finite() {
            xml.push_str(&format!("{indent}{lon:.6},{lat:.6},0\n"));
        }
    }
    if close
        && let Some(&(lat, lon)) = points.first()
        && lat.is_finite()
        && lon.is_finite()
    {
        xml.push_str(&format!("{indent}{lon:.6},{lat:.6},0\n"));
    }
}

/// Escapes the five XML special characters for text and attribute values.
fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// ---------------------------------------------------------------------------
// GeoJSON Exporters
// ---------------------------------------------------------------------------

pub fn export_coverage_geojson(coverage: &[HexCell], path: &Path) -> Result<(), String> {
    export_coverage_geojson_cancellable(
        coverage,
        path,
        &crate::export_job::ExportControl::default(),
    )
}

/// One Polygon feature per cell with a drawable ring (3+ finite points once closed).
/// Cells whose terrain was unavailable offline carry a null `snr_db`, not a number.
/// `snr_db` is the fade margin in dB (legacy field name).
fn export_coverage_geojson_cancellable(
    coverage: &[HexCell],
    path: &Path,
    control: &crate::export_job::ExportControl,
) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("Failed to create GeoJSON file: {e}"))?;
    let mut writer = control.writer(std::io::BufWriter::new(file));
    let failed = |error: std::io::Error| format!("Failed to write GeoJSON file: {error}");
    writer
        .write_all(b"{\"type\":\"FeatureCollection\",\"features\":[\n")
        .map_err(failed)?;
    let mut separator: &[u8] = b"";

    for cell in coverage {
        control.check()?;
        if cell.polygon.is_empty() {
            continue;
        }
        let mut rings = Vec::new();
        let mut ring_coords = Vec::new();
        for &(lat, lon) in &cell.polygon {
            if lat.is_finite() && lon.is_finite() {
                ring_coords.push(serde_json::json!([lon, lat]));
            }
        }
        if let Some(&(lat, lon)) = cell.polygon.first()
            && lat.is_finite()
            && lon.is_finite()
        {
            ring_coords.push(serde_json::json!([lon, lat]));
        }
        if ring_coords.len() < 3 {
            continue;
        }
        rings.push(ring_coords);

        let geometry = serde_json::json!({
            "type": "Polygon",
            "coordinates": rings
        });

        let properties = serde_json::json!({
            "snr_db": if cell.unavailable_offline { None } else { Some(cell.snr_db) },
            "status": if cell.unavailable_offline { "unavailable_offline" } else { "evaluated" },
            "best_unit": cell.best_unit.as_ref().map(|b| b.winner_index),
            "serving_sites": cell.best_unit.as_ref().map(|b| &b.nodes),
            "site_margins_db": cell.best_unit.as_ref().map(|b| &b.margins),
            "directional_site_margins_db": cell.best_unit.as_ref().filter(|b| !b.directional_margins.is_empty()).map(|b| &b.directional_margins),
            "service_mode": if cell.best_unit.as_ref().is_some_and(|b| !b.directional_margins.is_empty()) { "same_site_two_way" } else { "single_direction" },
        });

        writer.write_all(separator).map_err(failed)?;
        serde_json::to_writer(
            &mut writer,
            &serde_json::json!({
                "type": "Feature",
                "geometry": geometry,
                "properties": properties
            }),
        )
        .map_err(|error| format!("Failed to write GeoJSON feature: {error}"))?;
        separator = b",\n";
    }

    writer
        .write_all(b"\n]}\n")
        .and_then(|()| writer.flush())
        .map_err(failed)
}

/// Writes nodes as Points and in-scope links as two-point LineStrings; coordinates
/// are `[lon, lat]` per GeoJSON.
pub fn export_network_geojson(scope: &GisExportScope, path: &Path) -> Result<(), String> {
    let mut features = Vec::new();

    // Node Points
    for node in &scope.nodes {
        scope.control.check()?;
        if node.lat.is_finite() && node.lon.is_finite() {
            let rf = scope.rf_for(node.id);
            features.push(serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [node.lon, node.lat]
                },
                "properties": {
                    "id": node.id,
                    "name": node.name,
                    "shortname": node.shortname,
                    "coverage_range_m": node.coverage_range_m,
                    "tx_power_dbm": rf.tx_power_dbm,
                    "gain_dbi": rf.antenna_gain_dbi,
                    "height_m": rf.antenna_height_m,
                    "freq_mhz": scope.frequency_mhz
                }
            }));
        }
    }

    // Link LineStrings
    let node_map = scope.node_map();
    for link in &scope.links {
        scope.control.check()?;
        if let (Some(src), Some(dst)) =
            (node_map.get(&link.source_id), node_map.get(&link.target_id))
            && src.lat.is_finite()
            && src.lon.is_finite()
            && dst.lat.is_finite()
            && dst.lon.is_finite()
        {
            features.push(serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "LineString",
                    "coordinates": [
                        [src.lon, src.lat],
                        [dst.lon, dst.lat]
                    ]
                },
                "properties": {
                    "source_id": link.source_id,
                    "target_id": link.target_id,
                    "path_loss_db": link.path_loss_db,
                    "snr_db": link.snr_db,
                    "rsl_dbm": link.rsl_dbm,
                    "distance_m": crate::engine::terrain::haversine_distance_m(
                        src.lat, src.lon, dst.lat, dst.lon
                    )
                }
            }));
        }
    }

    let root = serde_json::json!({
        "type": "FeatureCollection",
        "features": features
    });

    let json_str = serde_json::to_string_pretty(&root)
        .map_err(|e| format!("Failed to serialize network GeoJSON: {e}"))?;
    scope.control.check()?;
    let mut file =
        File::create(path).map_err(|e| format!("Failed to create network GeoJSON file: {e}"))?;
    file.write_all(json_str.as_bytes())
        .map_err(|e| format!("Failed to write network GeoJSON file: {e}"))?;

    Ok(())
}

/// Write the custom vector reference overlays to their own GeoJSON
/// FeatureCollection, tagging every feature with the layer it came from.
pub fn export_vector_layers_geojson(
    overlays: &[&VectorOverlay],
    path: &Path,
) -> Result<(), String> {
    export_vector_layers_geojson_cancellable(
        overlays,
        path,
        &crate::export_job::ExportControl::default(),
    )
}

fn export_vector_layers_geojson_cancellable(
    overlays: &[&VectorOverlay],
    path: &Path,
    control: &crate::export_job::ExportControl,
) -> Result<(), String> {
    let mut features = Vec::new();

    for layer in overlays {
        control.check()?;
        for feature in layer.features.iter() {
            control.check()?;
            let geometry = match &feature.geometry {
                VectorGeometry::Point { lat, lon } => serde_json::json!({
                    "type": "Point",
                    "coordinates": [lon, lat]
                }),
                VectorGeometry::LineString { points } => serde_json::json!({
                    "type": "LineString",
                    "coordinates": geojson_coords(points)
                }),
                VectorGeometry::Polygon {
                    exterior,
                    interiors,
                } => {
                    let mut rings = vec![geojson_ring(exterior)];
                    rings.extend(interiors.iter().map(|ring| geojson_ring(ring)));
                    serde_json::json!({
                        "type": "Polygon",
                        "coordinates": rings
                    })
                }
            };

            features.push(serde_json::json!({
                "type": "Feature",
                "geometry": geometry,
                "properties": {
                    "layer_id": layer.id,
                    "layer_name": layer.name,
                    "name": feature.name
                }
            }));
        }
    }

    let root = serde_json::json!({
        "type": "FeatureCollection",
        "features": features
    });

    let json_str = serde_json::to_string_pretty(&root)
        .map_err(|e| format!("Failed to serialize vector layer GeoJSON: {e}"))?;
    let mut file = File::create(path)
        .map_err(|e| format!("Failed to create vector layer GeoJSON file: {e}"))?;
    file.write_all(json_str.as_bytes())
        .map_err(|e| format!("Failed to write vector layer GeoJSON file: {e}"))?;

    Ok(())
}

/// GeoJSON stores positions as `[lon, lat]`; overlays hold them as `(lat, lon)`.
fn geojson_coords(points: &[(f64, f64)]) -> Vec<serde_json::Value> {
    points
        .iter()
        .filter(|(lat, lon)| lat.is_finite() && lon.is_finite())
        .map(|(lat, lon)| serde_json::json!([lon, lat]))
        .collect()
}

/// Same as [`geojson_coords`], with the first position repeated so the ring is
/// closed as GeoJSON requires.
fn geojson_ring(points: &[(f64, f64)]) -> Vec<serde_json::Value> {
    let mut ring = geojson_coords(points);
    if let Some(first) = ring.first().cloned()
        && ring.last() != Some(&first)
    {
        ring.push(first);
    }
    ring
}

// ---------------------------------------------------------------------------
// GeoTIFF Exporter
// ---------------------------------------------------------------------------

/// Write the coverage raster and its `.tfw` world file, returning the path of
/// the world file.
///
/// Embedded GeoTIFF tags describe WGS84 longitude/latitude, north-up pixels,
/// and area registration. The sidecar retains the same pixel-center placement
/// for readers using ESRI world files.
pub fn export_coverage_geotiff(
    coverage: &[HexCell],
    path: &Path,
    mode: GeoTiffRasterMode,
) -> Result<PathBuf, String> {
    export_coverage_geotiff_cancellable(
        coverage,
        path,
        mode,
        &crate::export_job::ExportControl::default(),
    )
}

/// Rasterizes onto a fixed 512x512 grid spanning the coverage bounding box. A pixel takes a
/// cell's value when its center lies inside the cell's hexagon (see `cell_pixels`), so
/// neighbours do not overlap. A degenerate (single-point) extent gets a 1e-4 degree pixel so
/// the transform stays valid.
/// The GeoTIFF pixel grid: `width` x `height` pixels, north-up, with its top-left corner at
/// (`max_lat`, `min_lon`) and `lon_step`/`lat_step` degrees per pixel.
struct RasterGrid {
    width: usize,
    height: usize,
    min_lon: f64,
    max_lat: f64,
    lon_step: f64,
    lat_step: f64,
}

/// Indices of the pixels whose centers lie inside `polygon` (`(lat, lon)` points). A cell
/// smaller than a pixel can contain no pixel center; it then claims the pixel under its
/// centroid, so no cell disappears from a coarse export.
fn cell_pixels(polygon: &[(f64, f64)], grid: &RasterGrid) -> Vec<usize> {
    let finite: Vec<(f64, f64)> = polygon
        .iter()
        .copied()
        .filter(|(lat, lon)| lat.is_finite() && lon.is_finite())
        .collect();
    if finite.is_empty() {
        return Vec::new();
    }
    let column = |lon: f64| ((lon - grid.min_lon) / grid.lon_step).floor();
    let row = |lat: f64| ((grid.max_lat - lat) / grid.lat_step).floor();
    let clamp_x = |x: f64| x.clamp(0.0, (grid.width - 1) as f64) as usize;
    let clamp_y = |y: f64| y.clamp(0.0, (grid.height - 1) as f64) as usize;
    let (mut min_lat, mut max_lat, mut min_lon, mut max_lon) =
        (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for &(lat, lon) in &finite {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
    }
    let mut pixels = Vec::new();
    for y in clamp_y(row(max_lat))..=clamp_y(row(min_lat)) {
        let lat = grid.max_lat - (y as f64 + 0.5) * grid.lat_step;
        for x in clamp_x(column(min_lon))..=clamp_x(column(max_lon)) {
            let lon = grid.min_lon + (x as f64 + 0.5) * grid.lon_step;
            if point_in_ring(lat, lon, &finite) {
                pixels.push(y * grid.width + x);
            }
        }
    }
    if pixels.is_empty() {
        let count = finite.len() as f64;
        let lat = finite.iter().map(|p| p.0).sum::<f64>() / count;
        let lon = finite.iter().map(|p| p.1).sum::<f64>() / count;
        pixels.push(clamp_y(row(lat)) * grid.width + clamp_x(column(lon)));
    }
    pixels
}

/// Even-odd point-in-polygon test on `(lat, lon)` vertices.
fn point_in_ring(lat: f64, lon: f64, ring: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut previous = ring[ring.len() - 1];
    for &current in ring {
        let ((lat_a, lon_a), (lat_b, lon_b)) = (current, previous);
        if (lat_a > lat) != (lat_b > lat)
            && lon < (lon_b - lon_a) * (lat - lat_a) / (lat_b - lat_a) + lon_a
        {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

fn export_coverage_geotiff_cancellable(
    coverage: &[HexCell],
    path: &Path,
    mode: GeoTiffRasterMode,
    control: &crate::export_job::ExportControl,
) -> Result<PathBuf, String> {
    const NO_RECEIVED_POWER: &str =
        "Coverage stores fade margin, so received-power GeoTIFF export is unavailable.";
    if mode == GeoTiffRasterMode::RxPowerDbm {
        return Err(NO_RECEIVED_POWER.into());
    }
    if coverage.is_empty() {
        return Err("No coverage data available to export to GeoTIFF.".to_string());
    }

    // Compute bounding box
    let mut min_lat = f64::MAX;
    let mut max_lat = f64::MIN;
    let mut min_lon = f64::MAX;
    let mut max_lon = f64::MIN;

    for cell in coverage {
        control.check()?;
        for &(lat, lon) in &cell.polygon {
            if lat.is_finite() && lon.is_finite() {
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
            }
        }
    }

    if min_lat > max_lat || min_lon > max_lon {
        return Err("Coverage data contains no valid finite geographic coordinates.".to_string());
    }
    if min_lat < -90.0 || max_lat > 90.0 || min_lon < -180.0 || max_lon > 180.0 {
        return Err("Coverage coordinates must be within WGS84 latitude/longitude bounds.".into());
    }

    let width = 512usize;
    let height = 512usize;
    let lat_range = (max_lat - min_lat).max(0.0);
    let lon_range = (max_lon - min_lon).max(0.0);

    let lat_step = if lat_range < 1e-9 {
        1e-4
    } else {
        lat_range / height as f64
    };
    let lon_step = if lon_range < 1e-9 {
        1e-4
    } else {
        lon_range / width as f64
    };

    let grid = RasterGrid {
        width,
        height,
        min_lon,
        max_lat,
        lon_step,
        lat_step,
    };

    let file = File::create(path).map_err(|e| format!("Failed to create GeoTIFF file: {e}"))?;

    let file = control.writer(file);
    match mode {
        GeoTiffRasterMode::ColorCategories => {
            // RGBA palette image
            let mut raster = vec![0u8; width * height * 4];
            for cell in coverage {
                control.check()?;
                if cell.polygon.is_empty() || cell.unavailable_offline {
                    continue;
                }
                for pixel in cell_pixels(&cell.polygon, &grid) {
                    let idx = pixel * 4;
                    raster[idx] = cell.color_rgba.0;
                    raster[idx + 1] = cell.color_rgba.1;
                    raster[idx + 2] = cell.color_rgba.2;
                    raster[idx + 3] = cell.color_rgba.3;
                }
            }

            let mut encoder = tiff::encoder::TiffEncoder::new(file)
                .map_err(|e| format!("TIFF encoder error: {e}"))?;
            let mut image = encoder
                .new_image::<tiff::encoder::colortype::RGBA8>(width as u32, height as u32)
                .map_err(|e| format!("TIFF image error: {e}"))?;
            write_geotiff_reference(image.encoder(), lon_step, lat_step, min_lon, max_lat)?;
            image
                .write_data(&raster)
                .map_err(|e| format!("Failed to write RGBA GeoTIFF: {e}"))?;
        }
        GeoTiffRasterMode::SnrDb => {
            // Float32 raster
            let mut raster = vec![-9999.0f32; width * height];
            for cell in coverage {
                control.check()?;
                if cell.polygon.is_empty() || cell.unavailable_offline {
                    continue;
                }
                if !cell.snr_db.is_finite() {
                    continue;
                }
                let val = cell.snr_db as f32;

                for pixel in cell_pixels(&cell.polygon, &grid) {
                    raster[pixel] = val;
                }
            }

            let mut encoder = tiff::encoder::TiffEncoder::new(file)
                .map_err(|e| format!("TIFF encoder error: {e}"))?;
            let mut image = encoder
                .new_image::<tiff::encoder::colortype::Gray32Float>(width as u32, height as u32)
                .map_err(|e| format!("TIFF image error: {e}"))?;
            write_geotiff_reference(image.encoder(), lon_step, lat_step, min_lon, max_lat)?;
            image
                .encoder()
                .write_tag(tiff::tags::Tag::GdalNodata, "-9999")
                .map_err(|e| format!("Failed to write TIFF NoData: {e}"))?;
            image
                .write_data(&raster)
                .map_err(|e| format!("Failed to write Float32 GeoTIFF: {e}"))?;
        }
        GeoTiffRasterMode::RxPowerDbm => return Err(NO_RECEIVED_POWER.into()),
    }

    let world_path = path.with_extension("tfw");
    write_world_file(&world_path, lon_step, lat_step, min_lon, max_lat)?;
    Ok(world_path)
}

/// Adds the GeoTIFF georeferencing tags (north-up, EPSG:4326, area-registered) with
/// the raster's north-west corner and per-pixel degree steps.
pub(crate) fn write_geotiff_reference<
    W: std::io::Write + std::io::Seek,
    K: tiff::encoder::TiffKind,
>(
    encoder: &mut tiff::encoder::DirectoryEncoder<'_, W, K>,
    lon_step: f64,
    lat_step: f64,
    west: f64,
    north: f64,
) -> Result<(), String> {
    use tiff::tags::Tag;
    // OGC GeoTIFF: ModelTypeGeographic, RasterPixelIsArea, EPSG:4326.
    // The tiepoint is the pixel corner; the world file adds half a pixel.
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326];
    encoder
        .write_tag(Tag::GeoKeyDirectoryTag, keys.as_slice())
        .and_then(|()| {
            encoder.write_tag(
                Tag::ModelPixelScaleTag,
                [lon_step, lat_step, 0.0].as_slice(),
            )
        })
        .and_then(|()| {
            encoder.write_tag(
                Tag::ModelTiepointTag,
                [0.0, 0.0, 0.0, west, north, 0.0].as_slice(),
            )
        })
        .map_err(|error| format!("Failed to write embedded GeoTIFF reference: {error}"))
}

/// Write an ESRI world file describing the raster's pixel size and the center
/// of its top-left pixel, in degrees.
fn write_world_file(
    path: &Path,
    lon_step: f64,
    lat_step: f64,
    min_lon: f64,
    max_lat: f64,
) -> Result<(), String> {
    // Rows run north to south, so the Y pixel scale is negative. Lines 2 and 3
    // are the rotation terms, which are always zero for a north-up raster.
    let contents = format!(
        "{:.12}\n0.0\n0.0\n{:.12}\n{:.12}\n{:.12}\n",
        lon_step,
        -lat_step,
        min_lon + lon_step / 2.0,
        max_lat - lat_step / 2.0
    );

    let mut file =
        File::create(path).map_err(|e| format!("Failed to create GeoTIFF world file: {e}"))?;
    file.write_all(contents.as_bytes())
        .map_err(|e| format!("Failed to write GeoTIFF world file: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::NodeProfile;
    use crate::vector_layers::VectorFeature;

    fn sample_data(snr_db: f64) -> GisExportData {
        let nodes = vec![
            NodeProfile {
                id: crate::graph::models::deterministic_id("A"),
                name: "Node A".to_string(),
                lat: 45.0,
                lon: -122.0,
                ..Default::default()
            },
            NodeProfile {
                id: crate::graph::models::deterministic_id("B"),
                name: "Node B".to_string(),
                lat: 45.1,
                lon: -122.1,
                ..Default::default()
            },
        ];

        let links = vec![DirectedLink {
            source_id: nodes[0].id,
            target_id: nodes[1].id,
            path_loss_db: 110.0,
            snr_db,
            rsl_dbm: -75.0,
            receiver_noise: None,
            provenance: Default::default(),
        }];

        let node_rf = nodes
            .iter()
            .map(|n| {
                (
                    n.id,
                    NodeRfAttributes {
                        tx_power_dbm: 30.0,
                        antenna_gain_dbi: 6.0,
                        antenna_height_m: 12.0,
                    },
                )
            })
            .collect();

        GisExportData {
            nodes,
            links,
            node_rf,
            frequency_mhz: 910.525,
            ..Default::default()
        }
    }

    #[test]
    fn kml_string_contains_node_and_link_placemarks() {
        let data = sample_data(25.0);
        let kml = generate_kml_string(&GisExportScope::new(&data, &GisExportOptions::default()));

        assert!(kml.contains("<name>Node A</name>"));
        assert!(kml.contains("<name>Node B</name>"));
        assert!(kml.contains("Node A - Node B"));
        assert!(kml.contains("-122.000000,45.000000,0"));
    }

    #[test]
    fn kml_placemarks_carry_rf_extended_data() {
        let data = sample_data(25.0);
        let kml = generate_kml_string(&GisExportScope::new(&data, &GisExportOptions::default()));

        assert!(kml.contains("<Data name=\"tx_power_dbm\"><value>30.00</value></Data>"));
        assert!(kml.contains("<Data name=\"gain_dbi\"><value>6.00</value></Data>"));
        assert!(kml.contains("<Data name=\"height_m\"><value>12.00</value></Data>"));
        assert!(kml.contains("<Data name=\"freq_mhz\"><value>910.5250</value></Data>"));
        assert!(kml.contains("<Data name=\"path_loss_db\"><value>110.00</value></Data>"));
        assert!(kml.contains("<Data name=\"rsl_dbm\"><value>-75.00</value></Data>"));
        assert!(kml.contains("<Data name=\"distance_m\">"));
    }

    #[test]
    fn link_style_tracks_snr_quality_bands() {
        assert_eq!(link_quality_style_id(30.0), "linkStrong");
        assert_eq!(link_quality_style_id(25.0), "linkStrong");
        assert_eq!(link_quality_style_id(24.9), "linkGood");
        assert_eq!(link_quality_style_id(15.0), "linkGood");
        assert_eq!(link_quality_style_id(14.9), "linkMarginal");
        assert_eq!(link_quality_style_id(5.0), "linkMarginal");
        assert_eq!(link_quality_style_id(4.9), "linkWeak");
        assert_eq!(link_quality_style_id(f64::NAN), "linkWeak");
    }

    #[test]
    fn weak_link_is_colored_red_in_kml() {
        let data = sample_data(2.0);
        let kml = generate_kml_string(&GisExportScope::new(&data, &GisExportOptions::default()));

        assert!(kml.contains("<styleUrl>#linkWeak</styleUrl>"));
        assert!(kml.contains("<Style id=\"linkWeak\">"));
        assert!(kml.contains("<color>ff0000ff</color>"));
    }

    #[test]
    fn selection_only_drops_unselected_nodes_and_their_links() {
        let mut data = sample_data(25.0);
        data.selected_node_ids = std::iter::once(data.nodes[0].id).collect();

        let opts = GisExportOptions {
            selection_only: true,
            ..Default::default()
        };
        let scope = GisExportScope::new(&data, &opts);

        assert_eq!(scope.nodes.len(), 1);
        assert_eq!(scope.nodes[0].name, "Node A");
        assert!(
            scope.links.is_empty(),
            "link to an unselected node survived"
        );

        let kml = generate_kml_string(&scope);
        assert!(kml.contains("<name>Node A</name>"));
        assert!(!kml.contains("<name>Node B</name>"));
    }

    #[test]
    fn vector_overlays_only_export_when_enabled_and_requested() {
        let mut data = sample_data(25.0);
        data.vector_overlays = vec![
            VectorOverlay {
                id: "layer-on".to_string(),
                name: "Service Area".to_string(),
                enabled: true,
                features: vec![VectorFeature {
                    name: Some("Boundary".to_string()),
                    geometry: VectorGeometry::LineString {
                        points: vec![(45.0, -122.0), (45.2, -122.2)],
                    },
                }]
                .into(),
                ..Default::default()
            },
            VectorOverlay {
                id: "layer-off".to_string(),
                name: "Hidden Layer".to_string(),
                enabled: false,
                ..Default::default()
            },
        ];

        let without = GisExportScope::new(&data, &GisExportOptions::default());
        assert!(without.vector_overlays.is_empty());
        assert!(!generate_kml_string(&without).contains("Vector Overlays"));

        let opts = GisExportOptions {
            export_vector_layers: true,
            ..Default::default()
        };
        let with = GisExportScope::new(&data, &opts);
        assert_eq!(with.vector_overlays.len(), 1);

        let kml = generate_kml_string(&with);
        assert!(kml.contains("<name>Vector Overlays</name>"));
        assert!(kml.contains("<name>Service Area</name>"));
        assert!(kml.contains("<name>Boundary</name>"));
        assert!(!kml.contains("Hidden Layer"));
    }

    /// A pointy-top hexagon of `radius` degrees around (`lat`, `lon`).
    fn hexagon(lat: f64, lon: f64, radius: f64) -> Vec<(f64, f64)> {
        (0..6)
            .map(|corner| {
                let angle = (60.0 * corner as f64 + 30.0).to_radians();
                (lat + radius * angle.sin(), lon + radius * angle.cos())
            })
            .collect()
    }

    #[test]
    fn neighbouring_hexes_paint_disjoint_pixels_and_skip_their_corners() {
        let radius = 0.01;
        let width = radius * 3.0_f64.sqrt();
        let left = hexagon(45.0, -122.0, radius);
        let right = hexagon(45.0, -122.0 + width, radius);
        let grid = RasterGrid {
            width: 64,
            height: 64,
            min_lon: -122.0 - width,
            max_lat: 45.0 + radius,
            lon_step: 2.0 * width / 64.0,
            lat_step: 2.0 * radius / 64.0,
        };
        let a: std::collections::HashSet<_> = cell_pixels(&left, &grid).into_iter().collect();
        let b: std::collections::HashSet<_> = cell_pixels(&right, &grid).into_iter().collect();
        assert!(!a.is_empty() && !b.is_empty());
        assert!(a.is_disjoint(&b), "hexagons overlap in the raster");
        // The top-left pixel is inside the left hexagon's bounding box but outside the hexagon.
        assert!(!a.contains(&0));
    }

    #[test]
    fn a_cell_smaller_than_a_pixel_still_lands() {
        let grid = RasterGrid {
            width: 4,
            height: 4,
            min_lon: -123.0,
            max_lat: 46.0,
            lon_step: 0.25,
            lat_step: 0.25,
        };
        assert_eq!(cell_pixels(&hexagon(45.6, -122.4, 0.001), &grid).len(), 1);
    }

    #[test]
    fn polygon_holes_reach_the_kml() {
        let mut data = sample_data(25.0);
        data.vector_overlays = vec![VectorOverlay {
            id: "holes".to_string(),
            name: "Lake".to_string(),
            enabled: true,
            features: vec![VectorFeature {
                name: Some("Shore".to_string()),
                geometry: VectorGeometry::Polygon {
                    exterior: vec![(45.0, -122.0), (45.0, -121.0), (46.0, -121.0)],
                    interiors: vec![vec![(45.2, -121.8), (45.2, -121.6), (45.4, -121.6)]],
                },
            }]
            .into(),
            ..Default::default()
        }];
        let opts = GisExportOptions {
            export_vector_layers: true,
            ..Default::default()
        };
        let kml = generate_kml_string(&GisExportScope::new(&data, &opts));
        assert_eq!(kml.matches("<innerBoundaryIs>").count(), 1);
        assert!(kml.contains("-121.800000,45.200000,0"));
    }

    #[test]
    fn geotiff_embeds_wgs84_and_matches_world_file_without_sidecar() {
        use tiff::tags::Tag;
        let directory = tempfile::tempdir().unwrap();
        let cells = [HexCell {
            polygon: vec![
                (45.0, -122.0),
                (45.0, -121.9),
                (45.1, -121.9),
                (45.1, -122.0),
            ],
            color_rgba: (0, 255, 0, 128),
            snr_db: 20.0,
            unavailable_offline: false,
            best_unit: None,
        }];
        let unsupported = directory.path().join("received_power.tif");
        assert!(
            export_coverage_geotiff(&cells, &unsupported, GeoTiffRasterMode::RxPowerDbm).is_err()
        );
        assert!(!unsupported.exists());
        for mode in [GeoTiffRasterMode::ColorCategories, GeoTiffRasterMode::SnrDb] {
            let path = directory.path().join(format!("{mode:?}.tif"));
            let sidecar = export_coverage_geotiff(&cells, &path, mode).unwrap();
            let world: Vec<f64> = std::fs::read_to_string(&sidecar)
                .unwrap()
                .lines()
                .map(|line| line.parse().unwrap())
                .collect();
            std::fs::remove_file(sidecar).unwrap();
            let mut decoder = tiff::decoder::Decoder::new(File::open(path).unwrap()).unwrap();
            let keys = decoder.get_tag_u16_vec(Tag::GeoKeyDirectoryTag).unwrap();
            assert_eq!(
                keys,
                [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326]
            );
            let scale = decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag).unwrap();
            let tie = decoder.get_tag_f64_vec(Tag::ModelTiepointTag).unwrap();
            assert!((scale[0] - world[0]).abs() < 1e-12);
            assert!((scale[1] + world[3]).abs() < 1e-12);
            assert!((tie[3] + scale[0] / 2.0 - world[4]).abs() < 1e-10);
            assert!((tie[4] - scale[1] / 2.0 - world[5]).abs() < 1e-10);
            if mode != GeoTiffRasterMode::ColorCategories {
                assert_eq!(
                    decoder
                        .get_tag_ascii_string(Tag::GdalNodata)
                        .unwrap()
                        .trim_end_matches('\0'),
                    "-9999"
                );
            }
        }
    }

    #[test]
    fn geotiff_export_writes_a_world_file() {
        let dir =
            std::env::temp_dir().join(format!("ridgecast_gis_export_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir should be creatable");
        let tif_path = dir.join("coverage.tif");

        let coverage = vec![HexCell {
            polygon: vec![
                (45.0, -122.0),
                (45.0, -121.9),
                (45.1, -121.9),
                (45.1, -122.0),
            ],
            color_rgba: (0, 255, 0, 128),
            snr_db: 20.0,
            unavailable_offline: false,
            best_unit: None,
        }];

        let world_path =
            export_coverage_geotiff(&coverage, &tif_path, GeoTiffRasterMode::ColorCategories)
                .expect("GeoTIFF export should succeed");
        assert_eq!(world_path, dir.join("coverage.tfw"));

        let contents = std::fs::read_to_string(&world_path).expect("world file should exist");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 6);

        let lon_step: f64 = lines[0].parse().expect("line 1 is the X pixel scale");
        let y_scale: f64 = lines[3].parse().expect("line 4 is the Y pixel scale");
        let origin_x: f64 = lines[4].parse().expect("line 5 is the top-left X center");
        let origin_y: f64 = lines[5].parse().expect("line 6 is the top-left Y center");

        assert_eq!(lines[1], "0.0");
        assert_eq!(lines[2], "0.0");
        assert!(lon_step > 0.0, "X pixel scale should be positive");
        assert!(y_scale < 0.0, "Y pixel scale should run north to south");
        assert!((origin_x - (-122.0 + lon_step / 2.0)).abs() < 1e-9);
        assert!((origin_y - (45.1 + y_scale / 2.0)).abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn geojson_reports_offline_cell_without_inventing_a_signal_value() {
        let path = std::env::temp_dir().join(format!(
            "ridgecast_offline_coverage_{}.geojson",
            std::process::id()
        ));
        let cells = [HexCell {
            polygon: vec![(45.0, -122.0), (45.0, -121.9), (45.1, -121.9)],
            color_rgba: (140, 80, 200, 180),
            snr_db: 0.0,
            unavailable_offline: true,
            best_unit: None,
        }];
        export_coverage_geojson(&cells, &path).unwrap();
        let result: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let properties = &result["features"][0]["properties"];
        assert_eq!(properties["status"], "unavailable_offline");
        assert!(properties["snr_db"].is_null());
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod planned_path_tests {
    use super::*;
    use crate::graph::models::NodeProfile;
    use crate::jobs::HexCell;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ridgecast_planned_paths_{label}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn data(with_coverage: bool) -> GisExportData {
        let node = NodeProfile {
            id: 1,
            name: "Alpha".to_string(),
            lat: 47.4,
            lon: -122.0,
            ..NodeProfile::default()
        };
        GisExportData {
            nodes: vec![node],
            links: Vec::new(),
            coverage: if with_coverage {
                vec![HexCell {
                    polygon: vec![
                        (47.40, -122.00),
                        (47.40, -121.99),
                        (47.41, -121.99),
                        (47.41, -122.00),
                    ],
                    color_rgba: (0, 200, 0, 150),
                    snr_db: 15.0,
                    unavailable_offline: false,
                    best_unit: None,
                }]
            } else {
                Vec::new()
            },
            vector_overlays: Vec::new(),
            selected_node_ids: Default::default(),
            node_rf: Default::default(),
            frequency_mhz: 915.0,
        }
    }

    fn options(output_dir: PathBuf, geotiff: bool) -> GisExportOptions {
        GisExportOptions {
            export_kml: true,
            export_kmz: true,
            export_geojson: true,
            export_geotiff: geotiff,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            export_vector_layers: false,
            selection_only: false,
            output_dir,
            base_filename: "pinned".to_string(),
        }
    }

    /// The naming is not guessable from `base_filename`, and a caller checking for
    /// clashes has to know the real names. This pins the declaration against what
    /// the writers actually produce: an earlier overwrite guard checked for
    /// `{stem}.geojson`, which is never written, so a second export silently
    /// destroyed the first.
    #[test]
    fn the_declared_paths_are_the_ones_actually_written() {
        let directory = temp_dir("with_coverage");
        let options = options(directory.clone(), true);
        let data = data(true);

        let declared = planned_paths(&options, !data.coverage.is_empty(), false);
        let created = export_gis_data(&data, &options).unwrap().created_files;

        let mut declared: Vec<_> = declared.iter().map(|path| path.to_owned()).collect();
        let mut created: Vec<_> = created.iter().map(|path| path.to_owned()).collect();
        declared.sort();
        created.sort();
        assert_eq!(declared, created);
        for path in &created {
            assert!(
                path.exists(),
                "{} was declared but not written",
                path.display()
            );
        }

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A GeoTIFF is a coverage raster, so with no coverage neither the writer nor
    /// the declaration should mention one.
    #[test]
    fn a_geotiff_is_neither_declared_nor_written_without_coverage() {
        let directory = temp_dir("no_coverage");
        let options = options(directory.clone(), true);
        let data = data(false);

        let declared = planned_paths(&options, false, false);
        let result = export_gis_data(&data, &options).unwrap();
        assert_eq!(result.skipped_formats, ["GeoTIFF (no coverage cells)"]);
        let created = result.created_files;

        assert!(
            !declared
                .iter()
                .any(|path| path.extension().is_some_and(|ext| ext == "tif")),
            "{declared:?}"
        );
        let mut declared: Vec<_> = declared.to_vec();
        let mut created: Vec<_> = created.to_vec();
        declared.sort();
        created.sort();
        assert_eq!(declared, created);

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn nothing_is_declared_when_no_format_is_selected() {
        let directory = temp_dir("none");
        let mut options = options(directory.clone(), false);
        options.export_kml = false;
        options.export_kmz = false;
        options.export_geojson = false;
        assert!(planned_paths(&options, true, false).is_empty());
        assert_eq!(
            export_gis_data(&data(true), &options).unwrap_err(),
            "Select at least one export format."
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn raster_only_export_requires_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let mut options = options(directory.path().to_path_buf(), true);
        options.export_kml = false;
        options.export_kmz = false;
        options.export_geojson = false;

        assert!(
            options
                .unavailable_reason(false)
                .unwrap()
                .contains("coverage")
        );
        assert!(export_gis_data(&data(false), &options).is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

        assert!(options.unavailable_reason(true).is_none());
        let result = export_gis_data(&data(true), &options).unwrap();
        assert_eq!(result.created_files.len(), 2);
        assert!(result.skipped_formats.is_empty());
    }
}
