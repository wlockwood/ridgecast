//! Deterministic compressed input and complete production artifact validation.
use crate::engine::lidar::{geometry, surface};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use surface::compiler::{self, BuildStage, BuildTimings, Trace};
use surface::runtime::{CompileConfig, SurfaceBackend};

/// Cell spacing in meters (3 ft), a common US LiDAR product resolution.
pub const SPACING_M: f64 = 0.9144;
/// Ceiling on scratch disk the benchmark may occupy: the fixture plus all in-flight artifacts.
const MAX_SCRATCH_BYTES: u64 = 256 * 1024 * 1024;
/// A synthetic compressed LAZ square (`side` cells per edge) written once per benchmark class.
pub struct Fixture {
    path: PathBuf,
    directory: PathBuf,
    side: usize,
    frame: geometry::LocalFrame,
    expected_returns: u64,
    dense: bool,
    pub checksum: String,
}
/// Planes built by the single-worker CPU compiler; every timed build must reproduce them.
pub struct Reference {
    dsm: Vec<f32>,
    dtm: Vec<f32>,
    obstruction: Vec<u8>,
    density: Vec<u8>,
    support: Vec<geometry::CellSupport>,
    ground: Vec<f32>,
}
impl Fixture {
    /// 2 when two concurrent builds' worst-case artifacts (about 26 bytes per cell plus 2 MiB)
    /// fit the scratch ceiling alongside the fixture, else 1. A single job is always 1.
    pub(super) fn pipeline_slots(&self, jobs: usize) -> Result<usize, String> {
        let file_bytes = std::fs::metadata(&self.path)
            .map_err(|e| e.to_string())?
            .len();
        let job_disk_peak = (self.side as u64)
            .saturating_mul(self.side as u64)
            .saturating_mul(26)
            .saturating_add(2 * 1024 * 1024);
        Ok(
            if jobs > 1
                && file_bytes.saturating_add(job_disk_peak.saturating_mul(2)) <= MAX_SCRATCH_BYTES
            {
                2
            } else {
                1
            },
        )
    }
    pub(super) fn admit_slots(&self, slots: usize) -> Result<(), String> {
        let fixture_bytes = std::fs::metadata(&self.path)
            .map_err(|e| e.to_string())?
            .len();
        let job_disk_peak = self.side as u64 * self.side as u64 * 26 + 2 * 1024 * 1024;
        if fixture_bytes.saturating_add(job_disk_peak.saturating_mul(slots as u64))
            > MAX_SCRATCH_BYTES
        {
            return Err("Concurrent cohort exceeds 256 MiB scratch admission.".into());
        }
        Ok(())
    }
    /// Writes `fixture.laz` into `directory`. Each cell center gets one ground return (class 2);
    /// dense fixtures add a second return (class 6) 9 m up on a checkerboard of 16-cell blocks
    /// (a roof) and 0.5 m elsewhere (low vegetation). Sparse fixtures keep every 8th cell
    /// in each axis to exercise interpolation. Checks `cancel` per row.
    pub fn new(
        directory: &Path,
        side: usize,
        dense: bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let path = directory.join("fixture.laz");
        let frame = geometry::LocalFrame::centered(0.0, 0.0);
        let mut builder = las::Builder::from((1, 4));
        builder.point_format = las::point::Format::new(6).map_err(|e| e.to_string())?;
        builder.point_format.is_compressed = true;
        // x/y are degrees here, so 1e-8 degrees is about a millimeter; z is meters.
        builder.transforms.x.scale = 0.00000001;
        builder.transforms.y.scale = 0.00000001;
        builder.transforms.z.scale = 0.001;
        let header = builder.into_header().map_err(|e| e.to_string())?;
        let mut writer = las::Writer::new(
            std::fs::File::create(&path).map_err(|e| e.to_string())?,
            header,
        )
        .map_err(|e| e.to_string())?;
        // Dense acquisitions retain two returns per cell. Sparse acquisitions
        // expose interpolation work without relabeling density across sizes.
        let step = if dense { 1 } else { 8 };
        for row in (0..side).step_by(step) {
            if cancel() {
                return Err("LiDAR benchmark canceled.".into());
            }
            for col in (0..side).step_by(step) {
                let x = (col as f64 + 0.5) * SPACING_M;
                let y = (side as f64 - row as f64 - 0.5) * SPACING_M;
                let (lat, lon) = frame.inverse(x, y);
                let ground = 100.0 + col as f64 * 0.006 + row as f64 * 0.004;
                let mut point = las::Point {
                    x: lon,
                    y: lat,
                    z: ground,
                    classification: las::point::Classification::new(2)
                        .map_err(|e| e.to_string())?,
                    return_number: 1,
                    number_of_returns: 1,
                    gps_time: Some(0.0),
                    ..Default::default()
                };
                writer
                    .write_point(point.clone())
                    .map_err(|e| e.to_string())?;
                if dense {
                    point.z += if (col / 16 + row / 16) % 3 == 0 {
                        9.0
                    } else {
                        0.5
                    };
                    point.classification =
                        las::point::Classification::new(6).map_err(|e| e.to_string())?;
                    writer.write_point(point).map_err(|e| e.to_string())?;
                }
            }
        }
        writer.close().map_err(|e| e.to_string())?;
        drop(writer);
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_SCRATCH_BYTES / 4 {
            return Err("LiDAR fixture exceeds scratch admission.".into());
        }
        let checksum = format!("{:x}", Sha256::digest(bytes));
        Ok(Self {
            path,
            directory: directory.to_path_buf(),
            side,
            frame,
            expected_returns: (side.div_ceil(step) * side.div_ceil(step)) as u64
                * if dense { 2 } else { 1 },
            dense,
            checksum,
        })
    }
    /// Runs the production LAZ-to-surface build over the whole fixture square and checks the
    /// accepted return count matches what `new` wrote. Uses whatever `with_config` is active.
    fn build(
        &self,
        cancel: &AtomicBool,
    ) -> Result<
        (
            surface::SurfacePair,
            crate::engine::lidar::report::SurfaceBuildReport,
        ),
        String,
    > {
        let extent = self.side as f64 * SPACING_M;
        let ring = vec![
            (0.0, 0.0),
            (extent, 0.0),
            (extent, extent),
            (0.0, extent),
            (0.0, 0.0),
        ];
        let mut build = surface::build_surfaces_from_laz(
            &self.path,
            &self.frame,
            Some(surface::SourceCrs::Wgs84),
            SPACING_M,
            &[ring],
            &[(0.0, extent, 0.0, extent)],
            cancel,
        )
        .map_err(|e| e.to_string())?;
        if build.report.accepted_points != self.expected_returns {
            return Err(format!(
                "LiDAR fixture accepted {} returns, expected {}.",
                build.report.accepted_points, self.expected_returns
            ));
        }
        let pair = build
            .pairs
            .pop()
            .ok_or_else(|| "LiDAR compiler produced no surface.".to_string())?;
        if pair.dsm.filled_cells() == 0 || pair.dtm.filled_cells() == 0 {
            return Err("LiDAR fixture has no populated surface cells.".into());
        }
        Ok((pair, build.report))
    }
    /// Builds the ground-truth planes on one CPU worker. Also checks the fixture's known cell
    /// (0,0): roof 9 m above ground, two surface returns, one ground return, 50% density.
    pub fn reference(
        &self,
        cancel_flag: &AtomicBool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Reference, String> {
        if cancel() {
            return Err("LiDAR benchmark canceled.".into());
        }
        surface::runtime::with_config(
            CompileConfig {
                backend: SurfaceBackend::Cpu,
                workers: 1,
            },
            || {
                let (pair, _) = self.build(cancel_flag)?;
                let obstruction = pair.try_obstruction().map_err(|e| e.to_string())?;
                let density = pair.try_density().map_err(|e| e.to_string())?;
                if self.dense
                    && ((pair.dsm.data[0] - pair.dtm.data[0] - 9.0).abs() > 0.001
                        || pair.support().cells[0].surface_returns != 2
                        || pair.support().cells[0].ground_returns != 1)
                {
                    return Err(
                        "LiDAR fixture did not preserve its known ground and roof returns.".into(),
                    );
                }
                if !density
                    .percent
                    .iter()
                    .any(|&value| value != geometry::DENSITY_NODATA)
                    || density.percent.first().copied() != Some(if self.dense { 50 } else { 0 })
                {
                    return Err("LiDAR fixture has no observed return density.".into());
                }
                Ok(Reference {
                    dsm: pair.dsm.data.clone(),
                    dtm: pair.dtm.data.clone(),
                    obstruction: obstruction.levels,
                    density: density.percent,
                    support: pair.support().cells.clone(),
                    ground: pair
                        .dtm
                        .try_decimated_cancellable(cancel_flag)
                        .map_err(|error| error.to_string())?
                        .data,
                })
            },
        )
    }
    /// Times `jobs` complete builds (compile, publish, reopen, validate against `reference`) on
    /// `backend` with `workers`, in waves of two when two slots fit. Artifacts are deleted after
    /// each build. `wall_seconds` covers the whole cohort including temp-dir creation.
    pub fn run(
        &self,
        backend: SurfaceBackend,
        workers: usize,
        jobs: usize,
        reference: &Reference,
        cancel_flag: &AtomicBool,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Result<BuildTimings, String> {
        let trace = Trace::default();
        let started = Instant::now();
        let directories = (0..jobs)
            .map(|_| {
                tempfile::Builder::new()
                    .prefix("cohort-")
                    .tempdir_in(&self.directory)
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let two_fit = self.pipeline_slots(jobs)? == 2;
        let retained = reference.dsm.len() as u64 * 4
            + reference.dtm.len() as u64 * 4
            + reference.obstruction.len() as u64
            + reference.density.len() as u64
            + reference.support.len() as u64 * 8
            + reference.ground.len() as u64 * 4;
        // The reference planes stay resident during the timed run, so subtract them from the
        // memory the compiler may plan with; otherwise it could overcommit.
        let available = surface::memory::available().saturating_sub(retained);
        trace
            .run(|| {
                surface::memory::with_available(available, || {
                    surface::runtime::with_config(CompileConfig { backend, workers }, || {
                        let compile = |directory: &tempfile::TempDir| {
                            surface::runtime::with_build_reservation(cancel_flag, || {
                                let failure = |detail| {
                                    crate::engine::lidar::SurfaceError::new(
                                        crate::engine::lidar::SurfaceErrorCode::SurfaceIncomplete,
                                        detail,
                                    )
                                };
                                if cancel() {
                                    return Err(crate::engine::lidar::SurfaceError::canceled());
                                }
                                let (pair, report) = self.build(cancel_flag).map_err(failure)?;
                                self.write_reopen(
                                    &pair,
                                    report,
                                    reference,
                                    directory.path(),
                                    cancel_flag,
                                )
                                .map_err(failure)?;
                                if cancel() {
                                    return Err(crate::engine::lidar::SurfaceError::canceled());
                                }
                                // Each consumed wave releases all artifact bytes before
                                // the next is admitted. TempDir owns cleanup on failure.
                                for name in [
                                    "benchmark-obs-0-0.tif",
                                    "benchmark-gnd-0-0.tif",
                                    "benchmark-den-0-0.tif",
                                    "benchmark-sup-0-0.bin",
                                    "surface.json",
                                ] {
                                    std::fs::remove_file(
                                        directory.path().join("published").join(name),
                                    )
                                    .map_err(|error| failure(error.to_string()))?;
                                }
                                std::fs::remove_file(directory.path().join("staged/surface.json"))
                                    .map_err(|error| failure(error.to_string()))?;
                                Ok(())
                            })
                        };
                        if two_fit {
                            surface::runtime::with_pipeline_limit(2, || {
                                directories.chunks(2).try_for_each(|wave| {
                                    surface::runtime::compile_cohort(wave, cancel_flag, &compile)
                                        .map(|_| ())
                                })
                            })
                        } else {
                            directories.iter().try_for_each(compile)
                        }
                    })
                })
            })
            .map_err(|error| error.to_string())?;
        let mut timings = trace.snapshot();
        timings.wall_seconds = started.elapsed().as_secs_f64();
        Ok(timings)
    }
    /// Verifies the compiled pair against the reference, publishes it in the production cache
    /// layout under `directory`, then reopens it and verifies the published planes too.
    fn write_reopen(
        &self,
        pair: &surface::SurfacePair,
        report: crate::engine::lidar::report::SurfaceBuildReport,
        reference: &Reference,
        directory: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let extent = self.side as u64 * self.side as u64;
        // This pre-admission covers worst-case raw surfaces and sidecars plus
        // production blob temporary replacement, independent of compression.
        let fixture_bytes = std::fs::metadata(&self.path)
            .map_err(|e| e.to_string())?
            .len();
        if fixture_bytes
            .saturating_add(extent.saturating_mul(32))
            .saturating_add(2 * 1024 * 1024)
            > MAX_SCRATCH_BYTES
        {
            return Err("LiDAR artifact set exceeds 256 MiB scratch admission.".into());
        }
        surface::runtime::cpu_stage(cancel, || {
            let _validation = compiler::span(BuildStage::ValidatePublish, 0, 1);
            if !numeric_equal(&pair.dsm.data, &reference.dsm)
                || !numeric_equal(&pair.dtm.data, &reference.dtm)
                || pair.support().cells != reference.support
            {
                return Err(crate::engine::lidar::SurfaceError::new(
                    crate::engine::lidar::SurfaceErrorCode::SurfaceIncomplete,
                    "LiDAR compiled pair differs from the CPU reference.",
                ));
            }
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        let extent_m = self.side as f64 * SPACING_M;
        let ring = [
            (0.0, 0.0),
            (extent_m, 0.0),
            (extent_m, extent_m),
            (0.0, extent_m),
            (0.0, 0.0),
        ];
        let published = crate::engine::itm_dsm::benchmark::publish_fixture(
            crate::engine::itm_dsm::benchmark::Publication {
                workspace: directory,
                pair,
                frame: self.frame,
                ring: &ring,
                report,
                cancel,
            },
        )
        .map_err(|error| error.to_string())?;
        surface::runtime::cpu_stage(cancel, || {
            let _validation = compiler::span(BuildStage::ValidatePublish, 0, 1);
            if !numeric_equal(&published.ground.values, &reference.ground)
                || published.ground.width != self.side.div_ceil(geometry::GROUND_DECIMATION)
                || published.ground.height != self.side.div_ceil(geometry::GROUND_DECIMATION)
                || published.obstruction.levels != reference.obstruction
                || published.density.percent != reference.density
                || published.support.cells != reference.support
            {
                return Err(crate::engine::lidar::SurfaceError::new(
                    crate::engine::lidar::SurfaceErrorCode::SurfaceIncomplete,
                    "Published LiDAR cache planes differ from the CPU reference.",
                ));
            }
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        Ok(())
    }
}
/// Equal within 1 mm; nodata must match exactly and non-finite values never match.
pub(super) fn numeric_equal(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(&a, &b)| {
            if a == geometry::NODATA || b == geometry::NODATA {
                a == b
            } else {
                a.is_finite() && b.is_finite() && (a - b).abs() <= 0.001
            }
        })
}

#[cfg(test)]
mod population_tests {
    use super::*;
    #[test]
    fn production_fixture_has_observed_ground_and_known_roof_returns() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(directory.path(), 256, true, &|| false).unwrap();
        let reference = fixture
            .reference(&AtomicBool::new(false), &|| false)
            .unwrap();
        assert_eq!(
            reference
                .dsm
                .iter()
                .filter(|&&value| value != geometry::NODATA)
                .count(),
            256 * 256
        );
        assert!((reference.dtm[0] - 100.0).abs() <= 0.001);
        assert!((reference.dsm[0] - reference.dtm[0] - 9.0).abs() <= 0.001);
        assert_eq!(reference.support[0].surface_returns, 2);
        assert_eq!(reference.support[0].ground_returns, 1);
        assert_eq!(reference.density[0], 50);
        assert!(
            reference
                .density
                .iter()
                .any(|&value| value != geometry::DENSITY_NODATA)
        );
    }
    #[test]
    fn benchmark_writes_real_published_cache_layout() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(directory.path(), 256, true, &|| false).unwrap();
        let cancel = AtomicBool::new(false);
        let reference = fixture.reference(&cancel, &|| false).unwrap();
        let (pair, report) = fixture.build(&cancel).unwrap();
        let output = tempfile::tempdir_in(directory.path()).unwrap();
        fixture
            .write_reopen(&pair, report, &reference, output.path(), &cancel)
            .unwrap();
        assert!(
            output.path().join("published/surface.json").is_file(),
            "benchmark must publish the real production manifest"
        );
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.path().join("published/surface.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["obstruction_files"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["ground_files"].as_array().unwrap().len(), 1);
        let ground = geometry::read_raster(
            &output
                .path()
                .join("published")
                .join(manifest["ground_files"][0].as_str().unwrap()),
            SPACING_M * geometry::GROUND_DECIMATION as f64,
        )
        .unwrap();
        assert_eq!(ground.values.len(), 32 * 32);
        assert!(!output.path().join("dsm.tif").exists());
        assert!(!output.path().join("dtm.tif").exists());
    }
    #[test]
    fn invalid_source_report_cannot_complete_publication_trial() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(directory.path(), 256, true, &|| false).unwrap();
        let cancel = AtomicBool::new(false);
        let reference = fixture.reference(&cancel, &|| false).unwrap();
        let (pair, mut report) = fixture.build(&cancel).unwrap();
        report.selected_nodes = 0;
        report.decoded_nodes = 1;
        let output = tempfile::tempdir_in(directory.path()).unwrap();
        let error = fixture
            .write_reopen(&pair, report, &reference, output.path(), &cancel)
            .unwrap_err();
        assert!(error.contains("invalid source report"), "{error}");
        assert!(!output.path().join("published/surface.json").exists());
    }
}
