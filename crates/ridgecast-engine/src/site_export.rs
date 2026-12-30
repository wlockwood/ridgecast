//! JSON round trips of complete Site Finder sessions and candidate table exports.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Versioned on-disk form of a site finder session.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SiteFinderExport {
    #[serde(default)]
    pub schema_version: crate::schema::Version,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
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
        schema_version: Default::default(),
        extensions: Default::default(),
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
            if let Some(target_calc) = &result.target_points {
                if !target_calc.raw_score.is_finite()
                    || target_calc
                        .min_fade_margin_db
                        .is_some_and(|margin| !margin.is_finite())
                    || target_calc.targets.len()
                        > crate::engine::site_assumptions::MAX_TARGET_POINTS
                {
                    anyhow::bail!("Invalid target points score calculation.");
                }
                let assumption_target_count = self
                    .assumptions
                    .as_ref()
                    .and_then(|assumptions| assumptions.target_points.as_ref())
                    .map(|tp| tp.targets.len());
                for target in &target_calc.targets {
                    if !target.distance_m.is_finite()
                        || target.distance_m < 0.0
                        || target
                            .fade_margin_db
                            .is_some_and(|margin| !margin.is_finite())
                        || target
                            .downlink_margin_db
                            .is_some_and(|margin| !margin.is_finite())
                        || target
                            .uplink_margin_db
                            .is_some_and(|margin| !margin.is_finite())
                        || target
                            .noise_floor_dbm
                            .is_some_and(|floor| !floor.is_finite())
                        || assumption_target_count.is_some_and(|count| target.target_index >= count)
                    {
                        anyhow::bail!("Invalid target point margin record.");
                    }
                }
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

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    fn result(lat: f64, lon: f64, resolution_m: f64, score: f32) -> crate::jobs::SiteFinderResult {
        crate::jobs::SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: None,
                target_points: None,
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
            schema_version: Default::default(),
            extensions: Default::default(),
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
}
