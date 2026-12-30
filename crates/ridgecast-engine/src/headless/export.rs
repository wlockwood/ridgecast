//! Writing a network and its coverage out as files.
//!
//! An analysis that exists only in a conversation is hard to act on. These
//! operations put it in a form the rest of someone's toolchain can read: KML or
//! KMZ for Google Earth, GeoJSON for anything web-based, GeoTIFF for GIS, CSV for
//! a spreadsheet.
//!
//! The writers themselves live in [`crate::gis_export`] and [`crate::site_export`]
//! and are already plain functions over owned data; this module supplies the two
//! things an automated caller needs on top: somewhere safe to write, and a refusal
//! when the request would produce a file that means nothing.
//!
//! # Not included
//!
//! Animated GIF and Site Finder pictures remain desktop features. Coverage map
//! pictures, KMZ overlays and web pages come from [`crate::coverage_map`].

use super::artifacts::CoverageArtifact;
use super::session::Session;
use crate::gis_export::{
    GeoTiffRasterMode, GisExportData, GisExportOptions, NodeRfAttributes,
    export_gis_data_cancellable,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Which formats to write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Formats {
    pub kml: bool,
    pub kmz: bool,
    pub geojson: bool,
    pub geotiff: bool,
}

impl Formats {
    pub fn any(&self) -> bool {
        self.kml || self.kmz || self.geojson || self.geotiff
    }

    /// Whether any selected format can actually carry a coverage raster.
    ///
    /// Only GeoTIFF does. Asking for a raster mode alongside a vector-only
    /// selection is a misunderstanding worth naming rather than ignoring.
    pub fn includes_raster(&self) -> bool {
        self.geotiff
    }
}

/// What to write, and where.
#[derive(Clone, Debug)]
pub struct ExportRequest {
    pub formats: Formats,
    /// Directory to write into. Created if missing.
    pub output_dir: PathBuf,
    /// Stem for the written files; each format appends its own extension.
    pub base_filename: String,
    /// What a GeoTIFF stores per pixel.
    pub geotiff_mode: GeoTiffRasterMode,
    /// Restrict the exported nodes and links to these.
    pub only_nodes: Option<HashSet<crate::graph::models::NodeId>>,
    /// Ask for the project's vector reference overlays. A headless session has none, so the
    /// exporter is handed an empty overlay list and the outcome carries a note saying so.
    pub include_vector_overlays: bool,
    /// Replace files already at these paths.
    pub overwrite: bool,
}

impl ExportRequest {
    pub fn new(output_dir: PathBuf, base_filename: String) -> Self {
        Self {
            formats: Formats {
                geojson: true,
                ..Formats::default()
            },
            output_dir,
            base_filename,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            only_nodes: None,
            include_vector_overlays: false,
            overwrite: false,
        }
    }

    fn validate(&self, has_coverage: bool) -> Result<(), String> {
        if !self.formats.any() {
            return Err(
                "no format selected; set at least one of kml, kmz, geojson or geotiff".to_string(),
            );
        }
        validate_stem(&self.base_filename)?;
        if self.formats.geotiff && !has_coverage {
            return Err(
                "a GeoTIFF is a coverage raster, and no coverage was given. Run start_coverage \
                 and pass its coverage_id, or export a vector format instead."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Every filename this request may write, for callers enforcing a destination policy.
    pub fn planned_paths(&self, has_coverage: bool) -> Result<Vec<PathBuf>, String> {
        self.paths(has_coverage, self.include_vector_overlays)
    }

    fn paths(&self, has_coverage: bool, has_layers: bool) -> Result<Vec<PathBuf>, String> {
        self.validate(has_coverage)?;
        let options = GisExportOptions {
            export_kml: self.formats.kml,
            export_kmz: self.formats.kmz,
            export_geojson: self.formats.geojson,
            export_geotiff: self.formats.geotiff,
            geotiff_mode: self.geotiff_mode,
            export_vector_layers: has_layers,
            selection_only: self.only_nodes.is_some(),
            output_dir: self.output_dir.clone(),
            base_filename: self.base_filename.trim().to_string(),
        };
        Ok(crate::gis_export::planned_paths(
            &options,
            has_coverage,
            has_layers,
        ))
    }
}

/// Rejects a `base_filename` that is really a path.
///
/// A stem carrying a separator or `..` would write outside the directory the
/// caller named, which is not what naming a filename asks for.
fn validate_stem(base_filename: &str) -> Result<(), String> {
    let stem = base_filename.trim();
    if stem.is_empty() {
        return Err("base_filename cannot be blank".to_string());
    }
    if stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return Err(format!(
            "base_filename {stem:?} must be a filename, not a path: it cannot contain a separator \
             or `..`"
        ));
    }
    // Separators are not the only way out. On Windows "C:report" is
    // drive-relative, and output_dir.join("C:report") yields "C:report" -- the
    // directory the caller named is discarded outright and the file lands on
    // another drive. Asking whether the stem parses as exactly one ordinary
    // component catches that and anything else of the same shape, while
    // leaving a colon alone on platforms where it is an ordinary character.
    let mut components = std::path::Path::new(stem).components();
    let is_one_plain_name = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if !is_one_plain_name {
        return Err(format!(
            "base_filename {stem:?} must be a plain filename. As written it names a location \
             rather than a file, so the export would not land in output_dir."
        ));
    }
    #[cfg(windows)]
    if stem.contains(':') {
        return Err(
            "base_filename must be a plain filename, without ':' or alternate data streams".into(),
        );
    }
    Ok(())
}

/// Records a written file, reporting where it actually landed.
///
/// The path is made absolute rather than echoed back as given. A caller that
/// passes a relative path, or a POSIX-style one to a Windows build, gets a file
/// somewhere it did not quite expect; repeating its own input would leave the
/// person unable to find it.
fn written(path: PathBuf) -> WrittenFile {
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    WrittenFile {
        path: std::path::absolute(&path).unwrap_or(path),
        bytes,
    }
}

/// What an export wrote.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExportOutcome {
    pub created_files: Vec<WrittenFile>,
    pub nodes_exported: usize,
    pub links_exported: usize,
    pub coverage_cells_exported: usize,
    /// Things a person should know about what they just got.
    pub notes: Vec<String>,
    pub summary: String,
}

/// One file that was written.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WrittenFile {
    pub path: PathBuf,
    pub bytes: u64,
}

/// Writes a network, and optionally a coverage result, to disk.
pub fn export(
    session: &Session,
    coverage: Option<&CoverageArtifact>,
    request: &ExportRequest,
) -> Result<ExportOutcome, String> {
    export_cancellable(
        session,
        coverage,
        request,
        &crate::export_job::ExportControl::default(),
    )
}

/// Stage GIS files together and honor cancellation before publishing the group.
pub fn export_cancellable(
    session: &Session,
    coverage: Option<&CoverageArtifact>,
    request: &ExportRequest,
    control: &crate::export_job::ExportControl,
) -> Result<ExportOutcome, String> {
    control.check()?;
    let cells: Vec<crate::jobs::HexCell> = coverage
        .map(|artifact| artifact.cells.clone())
        .unwrap_or_default();
    request.validate(!cells.is_empty())?;

    let nodes: Vec<_> = session.mesh.nodes().cloned().collect();
    let node_rf = nodes
        .iter()
        .filter_map(|node| {
            session.mesh.resolve_node(node.id).map(|resolved| {
                (
                    node.id,
                    NodeRfAttributes {
                        tx_power_dbm: resolved.tx_power_dbm,
                        antenna_gain_dbi: resolved.antenna_gain_dbi,
                        antenna_height_m: resolved.antenna_height_agl,
                    },
                )
            })
        })
        .collect();
    let links: Vec<_> = session.mesh.links().cloned().collect();

    let selection = request.only_nodes.clone().unwrap_or_default();
    let selection_only = request.only_nodes.is_some();
    let nodes_exported = if selection_only {
        nodes
            .iter()
            .filter(|node| selection.contains(&node.id))
            .count()
    } else {
        nodes.len()
    };

    let mut notes = Vec::new();
    let mut vector_overlays = Vec::new();
    if request.include_vector_overlays {
        for layer in session
            .mesh
            .config
            .vector_overlays
            .iter()
            .filter(|layer| layer.enabled)
        {
            match &layer.load_error {
                Some(error) => notes.push(format!(
                    "Vector layer {} was left out because it could not be loaded: {error}",
                    layer.name
                )),
                None => vector_overlays.push(layer.clone()),
            }
        }
        if vector_overlays.is_empty() {
            notes.push("This network has no enabled vector layers to include.".to_string());
        }
    }
    let has_layers = !vector_overlays.is_empty();

    let data = GisExportData {
        nodes,
        links,
        coverage: cells,
        vector_overlays,
        selected_node_ids: selection,
        node_rf,
        frequency_mhz: session.mesh.frequency_mhz,
    };
    let options = GisExportOptions {
        export_kml: request.formats.kml,
        export_kmz: request.formats.kmz,
        export_geojson: request.formats.geojson,
        export_geotiff: request.formats.geotiff,
        geotiff_mode: request.geotiff_mode,
        export_vector_layers: request.include_vector_overlays,
        selection_only,
        output_dir: request.output_dir.clone(),
        base_filename: request.base_filename.trim().to_string(),
    };

    let coverage_cells = data.coverage.len();
    let links_exported = data.links.len();
    refuse_existing(request, &options, coverage_cells > 0, has_layers)?;
    let planned = request.paths(coverage_cells > 0, has_layers)?;
    let created =
        control.publish_group(&request.output_dir, &planned, request.overwrite, |stage| {
            let mut staged_options = options.clone();
            staged_options.output_dir = stage.to_path_buf();
            export_gis_data_cancellable(&data, &staged_options, control).map(|_| ())
        })?;
    let created_files: Vec<WrittenFile> = created.into_iter().map(written).collect();

    if links_exported == 0 {
        notes.push(
            "This network has no calculated links, so the export carries nodes only. Run \
             solve_links first if the links were wanted."
                .to_string(),
        );
    }
    if coverage_cells == 0 && request.formats.includes_raster() {
        notes.push("No coverage was included, so no raster was written.".to_string());
    }

    let summary = format!(
        "Wrote {} file(s) to {}: {} node(s), {} link(s){}.",
        created_files.len(),
        request.output_dir.display(),
        nodes_exported,
        links_exported,
        if coverage_cells > 0 {
            format!(" and {coverage_cells} coverage cell(s)")
        } else {
            String::new()
        }
    );

    Ok(ExportOutcome {
        created_files,
        nodes_exported,
        links_exported,
        coverage_cells_exported: coverage_cells,
        notes,
        summary,
    })
}

/// Refuses to replace files that are already there, unless told to.
///
/// This preflight provides a useful clash list. Group publication also enforces
/// no-overwrite atomically, including entries created after this check.
///
/// The candidate paths come from [`crate::gis_export::planned_paths`] rather than
/// being reconstructed here. An earlier version guessed at `{stem}.geojson`, which
/// the writers never produce, so GeoJSON and GeoTIFF exports were unguarded and a
/// second export silently destroyed the first.
fn refuse_existing(
    request: &ExportRequest,
    options: &GisExportOptions,
    has_coverage: bool,
    has_layers: bool,
) -> Result<(), String> {
    if request.overwrite {
        return Ok(());
    }
    let clashes: Vec<PathBuf> = crate::gis_export::planned_paths(options, has_coverage, has_layers)
        .into_iter()
        .filter(|path| path.symlink_metadata().is_ok())
        .collect();
    if clashes.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} file(s) already exist. Pass overwrite: true to replace, or choose another \
         base_filename: {}",
        clashes.len(),
        clashes
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// What to write from a coverage result alone.
#[derive(Clone, Debug)]
pub struct CoverageExportRequest {
    pub output_dir: PathBuf,
    pub base_filename: String,
    pub geojson: bool,
    pub geotiff: bool,
    pub geotiff_mode: GeoTiffRasterMode,
    /// Finished map pictures: titled, with basemap, site names, legend and scale.
    pub png: bool,
    pub jpeg: bool,
    /// Google Earth overlay.
    pub kmz: bool,
    /// Self-contained interactive web page.
    pub html: bool,
    /// Appearance of the four map formats above.
    pub map_style: crate::coverage_map::MapStyle,
    /// Site names and positions for the map formats.
    pub map_context: crate::coverage_map::MapContext,
    pub overwrite: bool,
}

impl CoverageExportRequest {
    pub fn new(output_dir: PathBuf, base_filename: String) -> Self {
        Self {
            output_dir,
            base_filename,
            geojson: true,
            geotiff: false,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            png: false,
            jpeg: false,
            kmz: false,
            html: false,
            map_style: Default::default(),
            map_context: Default::default(),
            overwrite: false,
        }
    }

    /// Final paths of the map formats, in the order png, jpeg, kmz, html.
    fn map_paths(&self) -> [Option<PathBuf>; 4] {
        let stem = self.base_filename.trim();
        [
            (self.png, "png"),
            (self.jpeg, "jpg"),
            (self.kmz, "kmz"),
            (self.html, "html"),
        ]
        .map(|(wanted, extension)| {
            wanted.then(|| {
                self.output_dir
                    .join(format!("{stem}_coverage_map.{extension}"))
            })
        })
    }

    fn validate(&self) -> Result<(), String> {
        if !self.geojson && !self.geotiff && self.map_paths().iter().all(Option::is_none) {
            return Err(
                "no format selected; set any of png, jpeg, kmz, html, geojson or geotiff"
                    .to_string(),
            );
        }
        validate_stem(&self.base_filename)
    }

    /// Includes the world-file sidecar when GeoTIFF is selected.
    pub fn planned_paths(&self) -> Result<Vec<PathBuf>, String> {
        self.validate()?;
        let mut paths = crate::gis_export::coverage_paths(
            &self.output_dir,
            self.base_filename.trim(),
            self.geojson,
            self.geotiff,
        );
        paths.extend(self.map_paths().into_iter().flatten());
        Ok(paths)
    }
}

/// Writes a retained coverage result on its own, without a network around it.
///
/// Separate from [`export`] because the question is different: "give me this
/// raster" needs no session, no node list and no decision about links. Going
/// through the network export for it would mean naming a session that has nothing
/// to do with the answer, and writing an empty network layer beside the raster.
pub fn export_coverage(
    coverage: &CoverageArtifact,
    request: &CoverageExportRequest,
) -> Result<ExportOutcome, String> {
    request.validate()?;
    if coverage.cells.is_empty() {
        return Err("this coverage result has no cells, so there is nothing to export".to_string());
    }

    let stem = request.base_filename.trim();
    let planned = request.planned_paths()?;
    let mut map_notes = Vec::new();
    let created_files = crate::export_job::ExportControl::default().publish_group(
        &request.output_dir,
        &planned,
        request.overwrite,
        |stage| {
            if request.geojson {
                crate::gis_export::export_coverage_geojson(
                    &coverage.cells,
                    &stage.join(format!("{stem}_coverage.geojson")),
                )?;
            }
            if request.geotiff {
                crate::gis_export::export_coverage_geotiff(
                    &coverage.cells,
                    &stage.join(format!("{stem}_coverage.tif")),
                    request.geotiff_mode,
                )?;
            }
            let [png, jpeg, kmz, html] = request
                .map_paths()
                .map(|path| path.and_then(|path| Some(stage.join(path.file_name()?))));
            if png.is_some() || jpeg.is_some() || kmz.is_some() || html.is_some() {
                map_notes = crate::coverage_map::write_maps(
                    coverage,
                    &request.map_context,
                    &request.map_style,
                    crate::coverage_map::MapOutputs {
                        png: png.as_deref(),
                        jpeg: jpeg.as_deref(),
                        kmz: kmz.as_deref(),
                        html: html.as_deref(),
                    },
                )?;
            }
            Ok(())
        },
    )?;
    let created_files: Vec<WrittenFile> = created_files.into_iter().map(written).collect();

    let unavailable = coverage
        .cells
        .iter()
        .filter(|cell| cell.unavailable_offline)
        .count();
    let mut notes = vec![format!(
        "Computed at {:.0} m cells out to {:.1} km from {} transmitter(s).",
        coverage.resolution_m,
        coverage.range_m / 1000.0,
        crate::coverage_map::transmitter_count(coverage)
    )];
    notes.extend(map_notes);
    if unavailable > 0 {
        // A hole in the raster that is not uncovered ground reads as one unless
        // it is called out.
        notes.push(format!(
            "{unavailable} cell(s) had no terrain and carry no prediction. They are holes in the \
             raster, not ground that is known to be uncovered."
        ));
    }

    let summary = format!(
        "Wrote {} file(s) to {}: {} coverage cell(s).",
        created_files.len(),
        request.output_dir.display(),
        coverage.cells.len()
    );

    Ok(ExportOutcome {
        created_files,
        nodes_exported: 0,
        links_exported: 0,
        coverage_cells_exported: coverage.cells.len(),
        notes,
        summary,
    })
}

/// What to write from a gap assessment.
#[derive(Clone, Debug)]
pub struct GapExportRequest {
    pub output_dir: PathBuf,
    pub base_filename: String,
    /// Also write a GeoTIFF raster of the poorly served cells.
    pub geotiff: bool,
    pub geotiff_mode: GeoTiffRasterMode,
    pub overwrite: bool,
}

impl GapExportRequest {
    pub fn new(output_dir: PathBuf, base_filename: String) -> Self {
        Self {
            output_dir,
            base_filename,
            geotiff: false,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            overwrite: false,
        }
    }

    /// Exact final filenames, including the raster's world-file sidecar.
    pub fn planned_paths(&self) -> Result<Vec<PathBuf>, String> {
        validate_stem(&self.base_filename)?;
        let stem = self.base_filename.trim();
        let mut planned = vec![self.output_dir.join(format!("{stem}_gaps.geojson"))];
        if self.geotiff {
            planned.push(self.output_dir.join(format!("{stem}_gaps.tif")));
            planned.push(self.output_dir.join(format!("{stem}_gaps.tfw")));
        }
        Ok(planned)
    }
}

/// Writes an inverted coverage map: the poorly served cells of an area.
///
/// A coverage layer shows where a network reaches; this shows where it falls
/// short, which is the layer wanted when the question is what to fix. Cells carry
/// the weak spot they belong to, matching the ranks in the gap report.
pub fn export_gaps(
    cells: &[crate::headless::gaps::RankedGapCell],
    threshold_db: f64,
    request: &GapExportRequest,
) -> Result<ExportOutcome, String> {
    validate_stem(&request.base_filename)?;
    if cells.is_empty() {
        return Err(
            "no cells fall short of the threshold in this area, so there is no gap map to write. \
             That is a result worth reporting on its own."
                .to_string(),
        );
    }
    let stem = request.base_filename.trim();

    let planned = request.planned_paths()?;
    let ranked: Vec<(usize, &crate::jobs::HexCell)> = cells
        .iter()
        .map(|entry| (entry.gap_rank, &entry.cell))
        .collect();
    let created = crate::export_job::ExportControl::default().publish_group(
        &request.output_dir,
        &planned,
        request.overwrite,
        |stage| {
            crate::gis_export::export_gap_geojson(
                &ranked,
                threshold_db,
                &stage.join(format!("{stem}_gaps.geojson")),
            )?;
            if request.geotiff {
                let raster: Vec<crate::jobs::HexCell> =
                    cells.iter().map(|entry| entry.cell.clone()).collect();
                crate::gis_export::export_coverage_geotiff(
                    &raster,
                    &stage.join(format!("{stem}_gaps.tif")),
                    request.geotiff_mode,
                )?;
            }
            Ok(())
        },
    )?;

    let created_files: Vec<WrittenFile> = created.into_iter().map(written).collect();

    let distinct_gaps = cells
        .iter()
        .map(|entry| entry.gap_rank)
        .collect::<std::collections::HashSet<_>>()
        .len();

    let summary = format!(
        "Wrote {} file(s) to {}: {} cell(s) across {distinct_gaps} weak spot(s).",
        created_files.len(),
        request.output_dir.display(),
        cells.len()
    );
    Ok(ExportOutcome {
        created_files,
        nodes_exported: 0,
        links_exported: 0,
        coverage_cells_exported: cells.len(),
        notes: vec![
            format!(
                "This is an inverted map: every polygon is ground below {threshold_db:.1} dB, not \
                 ground the network reaches."
            ),
            "Cells with no prediction are not drawn. Unknown ground is not a hole, and showing \
             it as one would map a problem that may not exist."
                .to_string(),
        ],
        summary,
    })
}

/// Writes every calculated link to a CSV, one row per directed link. Returns the number of
/// rows written; refuses an empty link set so the file is never a header with no rows.
pub fn export_links_csv(session: &Session, path: &Path, overwrite: bool) -> Result<u64, String> {
    export_links_csv_cancellable(
        session,
        path,
        overwrite,
        &crate::export_job::ExportControl::default(),
    )
}

pub fn export_links_csv_cancellable(
    session: &Session,
    path: &Path,
    overwrite: bool,
    control: &crate::export_job::ExportControl,
) -> Result<u64, String> {
    control.check()?;
    if path.exists() && !overwrite {
        return Err(format!(
            "{} already exists. Pass overwrite: true to replace it.",
            path.display()
        ));
    }
    if session.mesh.links().next().is_none() {
        return Err(
            "this network has no calculated links, so a links CSV would be empty. Run solve_links \
             first."
                .to_string(),
        );
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    crate::graph::link_csv::write_links_csv_cancellable(
        path,
        session.mesh.links(),
        overwrite,
        control,
    )
}

#[cfg(test)]
mod tests {
    fn coverage_fixture() -> CoverageArtifact {
        CoverageArtifact {
            id: crate::headless::CoverageId::placeholder(),
            session_id: crate::headless::SessionId::from_client_string("export-test"),
            cells: vec![crate::jobs::HexCell {
                polygon: vec![(47., -122.), (47.001, -122.), (47., -122.001)],
                color_rgba: (1, 2, 3, 255),
                snr_db: 9.,
                unavailable_offline: false,
                best_unit: None,
            }],
            resolution_m: 100.,
            range_m: 1000.,
            snr_good: 20.,
            snr_fair: 10.,
            snr_marginal: 0.,
            merge_mode: crate::jobs::CoverageMergeMode::BestUnit,
            node_ids: vec![1],
            created_unix: 1,
            bounds: None,
            provenance: None,
        }
    }

    #[test]
    fn coverage_export_replaces_hardlinked_entries_without_changing_outside_files() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("allowed");
        std::fs::create_dir(&output).unwrap();
        for extension in ["geojson", "tif", "tfw"] {
            let sentinel = root.path().join(format!("outside.{extension}"));
            std::fs::write(&sentinel, b"outside sentinel").unwrap();
            std::fs::hard_link(&sentinel, output.join(format!("cov_coverage.{extension}")))
                .unwrap();
        }
        let mut request = CoverageExportRequest::new(output, "cov".into());
        request.geotiff = true;
        request.overwrite = true;
        let result = export_coverage(&coverage_fixture(), &request).unwrap();
        assert_eq!(result.created_files.len(), 3);
        for extension in ["geojson", "tif", "tfw"] {
            assert_eq!(
                std::fs::read(root.path().join(format!("outside.{extension}"))).unwrap(),
                b"outside sentinel",
                "{extension}"
            );
            assert_ne!(
                std::fs::read(request.output_dir.join(format!("cov_coverage.{extension}")))
                    .unwrap(),
                b"outside sentinel",
                "{extension} must be replaced"
            );
        }
    }

    #[test]
    fn coverage_export_failure_preserves_previous_output_group() {
        let directory = tempfile::tempdir().unwrap();
        let previous = directory.path().join("cov_coverage.geojson");
        std::fs::write(&previous, b"previous geojson").unwrap();
        std::fs::create_dir(directory.path().join("cov_coverage.tfw")).unwrap();
        let mut request = CoverageExportRequest::new(directory.path().into(), "cov".into());
        request.geotiff = true;
        request.overwrite = true;
        assert!(export_coverage(&coverage_fixture(), &request).is_err());
        assert_eq!(std::fs::read(&previous).unwrap(), b"previous geojson");
        assert!(!directory.path().join("cov_coverage.tif").exists());
    }

    #[test]
    fn gap_export_replaces_hardlinked_outputs_and_raster_sidecars_safely() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("allowed");
        std::fs::create_dir(&output).unwrap();
        for extension in ["geojson", "tif", "tfw"] {
            let sentinel = directory.path().join(format!("outside.{extension}"));
            std::fs::write(&sentinel, b"outside sentinel").unwrap();
            std::fs::hard_link(sentinel, output.join(format!("cov_gaps.{extension}"))).unwrap();
        }
        let mut request = GapExportRequest::new(output, "cov".into());
        request.geotiff = true;
        request.overwrite = true;
        let cells = coverage_fixture()
            .cells
            .into_iter()
            .map(|cell| crate::headless::gaps::RankedGapCell { gap_rank: 1, cell })
            .collect::<Vec<_>>();
        let result = export_gaps(&cells, 10., &request).unwrap();
        assert_eq!(result.created_files.len(), 3);
        for extension in ["geojson", "tif", "tfw"] {
            assert_eq!(
                std::fs::read(directory.path().join(format!("outside.{extension}"))).unwrap(),
                b"outside sentinel"
            );
            assert_ne!(
                std::fs::read(request.output_dir.join(format!("cov_gaps.{extension}"))).unwrap(),
                b"outside sentinel",
                "{extension} must be replaced"
            );
        }
    }

    #[test]
    fn coverage_no_overwrite_counts_dangling_symlinks_as_existing() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let destination = directory.path().join("cov_coverage.geojson");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&missing, &destination);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&missing, &destination);
        if let Err(error) = linked {
            // Windows may require Developer Mode or symlink privilege.
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            return;
        }
        let request = CoverageExportRequest::new(directory.path().into(), "cov".into());
        assert!(export_coverage(&coverage_fixture(), &request).is_err());
        assert!(!missing.exists());
        assert!(destination.symlink_metadata().unwrap().is_symlink());
    }

    #[test]
    fn a_stem_that_names_a_location_rather_than_a_file_is_refused() {
        // Blocking separators is not enough. On Windows "C:report" is
        // drive-relative: joining it onto output_dir discards output_dir and
        // writes to another drive entirely. Verified against PathBuf::join.
        assert!(validate_stem("coverage").is_ok());
        #[cfg(windows)]
        {
            let error = validate_stem("C:report").unwrap_err();
            assert!(error.contains("plain filename"), "{error}");
            assert!(validate_stem(r"C:\\report").is_err());
            assert!(validate_stem("report:stream").is_err());
        }
        assert!(validate_stem("../escape").is_err());
        assert!(validate_stem("sub/dir").is_err());
    }

    use super::*;

    fn request() -> ExportRequest {
        ExportRequest::new(PathBuf::from("out"), "network".to_string())
    }

    #[test]
    fn a_default_request_writes_geojson_only() {
        let request = request();
        assert!(request.formats.geojson);
        assert!(!request.formats.geotiff);
        request.validate(false).unwrap();
    }

    #[test]
    fn selecting_no_format_is_refused() {
        let mut request = request();
        request.formats = Formats::default();
        let error = request.validate(true).unwrap_err();
        assert!(error.contains("no format selected"), "{error}");
    }

    #[test]
    fn a_geotiff_without_coverage_is_refused_rather_than_written_empty() {
        let mut request = request();
        request.formats.geotiff = true;
        let error = request.validate(false).unwrap_err();
        assert!(error.contains("coverage_id"), "{error}");
        // With coverage it is fine.
        request.validate(true).unwrap();
    }

    #[test]
    fn a_base_filename_that_is_really_a_path_is_refused() {
        // A stem carrying a separator would write outside the directory the
        // caller named, which is not what naming a filename asks for.
        for stem in ["../escape", "sub/dir", "sub\\dir"] {
            let mut request = request();
            request.base_filename = stem.to_string();
            let error = request.validate(true).unwrap_err();
            assert!(error.contains("filename, not a path"), "{stem}: {error}");
        }
    }

    #[test]
    fn a_blank_base_filename_is_refused() {
        let mut request = request();
        request.base_filename = "   ".to_string();
        assert!(request.validate(true).is_err());
    }

    #[test]
    fn only_geotiff_carries_a_raster() {
        assert!(
            Formats {
                geotiff: true,
                ..Formats::default()
            }
            .includes_raster()
        );
        assert!(
            !Formats {
                kml: true,
                kmz: true,
                geojson: true,
                geotiff: false
            }
            .includes_raster()
        );
    }

    #[test]
    fn an_existing_file_is_not_replaced_unless_asked() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast_export_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        // One of the names the GeoJSON writer actually produces. The earlier
        // fixture used `network.geojson`, which is never written, so it passed
        // against a guard that was checking the wrong paths.
        let existing = directory.join("network_coverage.geojson");
        std::fs::write(&existing, b"{}").unwrap();

        let mut request = ExportRequest::new(directory.clone(), "network".to_string());
        let options = GisExportOptions {
            export_kml: false,
            export_kmz: false,
            export_geojson: true,
            export_geotiff: false,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            export_vector_layers: false,
            selection_only: false,
            output_dir: directory.clone(),
            base_filename: "network".to_string(),
        };

        let error = refuse_existing(&request, &options, false, false).unwrap_err();
        assert!(error.contains("already exist"), "{error}");
        assert!(error.contains("overwrite"), "{error}");

        request.overwrite = true;
        refuse_existing(&request, &options, false, false).unwrap();

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_free_directory_passes_the_clash_check() {
        let directory = std::env::temp_dir().join(format!(
            "ridgecast_export_free_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let request = ExportRequest::new(directory.clone(), "fresh".to_string());
        let options = GisExportOptions {
            export_kml: true,
            export_kmz: false,
            export_geojson: true,
            export_geotiff: false,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            export_vector_layers: false,
            selection_only: false,
            output_dir: directory,
            base_filename: "fresh".to_string(),
        };
        refuse_existing(&request, &options, false, false).unwrap();
    }

    fn coverage_request() -> CoverageExportRequest {
        CoverageExportRequest::new(PathBuf::from("out"), "cov".to_string())
    }

    #[test]
    fn a_coverage_export_defaults_to_geojson_only() {
        let request = coverage_request();
        assert!(request.geojson);
        assert!(!request.geotiff);
        request.validate().unwrap();
    }

    #[test]
    fn a_coverage_export_with_no_format_is_refused() {
        let mut request = coverage_request();
        request.geojson = false;
        let error = request.validate().unwrap_err();
        assert!(error.contains("no format selected"), "{error}");
    }

    #[test]
    fn a_coverage_export_rejects_a_stem_that_is_really_a_path() {
        // The same rule as the network export, through the same check.
        for stem in ["../escape", "sub/dir"] {
            let mut request = coverage_request();
            request.base_filename = stem.to_string();
            assert!(request.validate().is_err(), "{stem}");
        }
    }

    #[test]
    fn both_export_shapes_agree_on_where_coverage_lands() {
        // A coverage-only export and a full one write the same content, so they
        // must not disagree about its filename.
        let directory = PathBuf::from("out");
        let shared = crate::gis_export::coverage_paths(&directory, "same", true, true);
        let options = GisExportOptions {
            export_kml: false,
            export_kmz: false,
            export_geojson: true,
            export_geotiff: true,
            geotiff_mode: GeoTiffRasterMode::ColorCategories,
            export_vector_layers: false,
            selection_only: false,
            output_dir: directory,
            base_filename: "same".to_string(),
        };
        let full = crate::gis_export::planned_paths(&options, true, false);
        for path in &shared {
            assert!(
                full.contains(path),
                "{} is not in the full export",
                path.display()
            );
        }
    }

    #[test]
    fn headless_export_links_csv_writes_links_with_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sub").join("links.csv");
        let mut session = Session {
            id: crate::headless::SessionId::from_client_string("1"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        let n1 = session.mesh.generate_node_id();
        let n2 = session.mesh.generate_node_id();
        session.mesh.add_node(crate::graph::models::NodeProfile {
            id: n1,
            name: "Node1".to_string(),
            ..Default::default()
        });
        session.mesh.add_node(crate::graph::models::NodeProfile {
            id: n2,
            name: "Node2".to_string(),
            ..Default::default()
        });
        session.mesh.add_link(crate::graph::models::DirectedLink {
            source_id: n1,
            target_id: n2,
            path_loss_db: 115.0,
            snr_db: 18.0,
            rsl_dbm: -82.0,
            receiver_noise: Some(crate::engine::ambient_noise::NoiseFloorSelection {
                modeled_noise_floor_dbm: -105.0,
                effective_noise_floor_dbm: -103.0,
                source: crate::engine::ambient_noise::NoiseFloorSource::Modeled,
            }),
            provenance: crate::engine::propagation::PredictionProvenance::new(
                crate::engine::propagation::PredictionMethod::ItmLongleyRice,
            ),
        });
        let written = export_links_csv(&session, &path, false).expect("csv export succeeds");
        assert_eq!(written, 1);
        assert!(path.exists());
    }
}
