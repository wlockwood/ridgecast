//! Cold-storage verification of the files needed for an offline calculation.
use crate::{
    engine::{
        disk_cache::{CacheCategory, clear_revision, content_revision},
        download_tracker,
        landcover::LandCoverManager,
        population::PopulationManager,
        terrain::TerrainManager,
    },
    offline_task::{self, Report, Requirements, Status},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Read};

mod files;
pub(crate) use files::{Files, local_surfaces, open_source, surface_files};

// Use the same token as preparation, including its task-local download cancellation.
pub use crate::export_job::ExportControl as CancellationToken;
pub type OfflineReadiness = Report;
const SCHEMA: u32 = 1;
const RECEIPT: &str = "offline-readiness-v1.json";

thread_local! {
    static INSPECTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Provider reads during verification must leave suspect files intact, even
/// for providers that normally remove unreadable data before retrying.
pub(crate) fn inspecting() -> bool {
    INSPECTING.get()
}

pub(crate) fn read_only<T>(cancel: &CancellationToken, operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            INSPECTING.set(self.0);
        }
    }
    let _restore = Restore(INSPECTING.replace(true));
    download_tracker::with_task_cancellation(cancel.flag.clone(), || {
        download_tracker::with_cached_downloads_only(operation)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Verified,
    Incomplete,
    Unknown,
    Stale,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpectedFile {
    pub layer: String,
    pub path_sha256: String,
    pub content_sha256: String,
}

/// No absolute paths, source credentials or coordinates in the local receipt.
/// The report retains the geometry whose digest is bound here.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    pub schema: u32,
    pub requirements_sha256: String,
    pub source_identity: String,
    pub cache_generation: [[u64; 2]; 5],
    pub expected_files: Vec<ExpectedFile>,
    pub layers: BTreeMap<String, State>,
}

fn generation(task: &Requirements) -> [[u64; 2]; 5] {
    use CacheCategory::*;
    [
        Some(Terrain),
        (task.land_cover || task.ambient_noise || task.measured_surfaces).then_some(LandCover),
        (task.population || task.ambient_noise).then_some(Population),
        task.measured_surfaces.then_some(LidarSurfaces),
        (task.basemap_zooms.is_some() || task.site_water_classification).then_some(MapTiles),
    ]
    .map(|category| category.map_or([0; 2], |c| [clear_revision(c), content_revision(c)]))
}

impl Evidence {
    /// UI-safe guard against a queued result racing a cache write or eviction.
    pub fn current(&self, task: &Requirements) -> bool {
        self.schema == SCHEMA && self.cache_generation == generation(task)
    }

    /// Keep one bounded, historical check at the active root. It is never
    /// loaded as live readiness. Only another disk read can establish that.
    pub fn persist(
        &self,
        terrain: &TerrainManager,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let destination = terrain.cache_dir().join(RECEIPT);
        cancel.publish(&destination, |path| {
            let file = File::create(path).map_err(|e| e.to_string())?;
            let mut writer = std::io::BufWriter::new(file);
            serde_json::to_writer(&mut writer, self).map_err(|e| e.to_string())?;
            std::io::Write::flush(&mut writer).map_err(|e| e.to_string())
        })
    }
}

/// A new check selects files via the configured provider cascade. A replay also
/// requires the original set and contents. Paths always come from the managers,
/// never from an imported receipt.
pub struct OfflineAreaManifest<'a> {
    task: &'a Requirements,
    terrain: &'a TerrainManager,
    cover: &'a LandCoverManager,
    population: &'a PopulationManager,
    expected: Option<&'a Evidence>,
    revisions: (u64, u64, [u8; 32]),
}

impl<'a> OfflineAreaManifest<'a> {
    pub fn new(
        task: &'a Requirements,
        terrain: &'a TerrainManager,
        cover: &'a LandCoverManager,
        population: &'a PopulationManager,
    ) -> Self {
        let revisions = (
            terrain.configuration_revision(),
            cover.worldcover_configuration_revision(),
            population.source_identity(),
        );
        Self {
            task,
            terrain,
            cover,
            population,
            expected: None,
            revisions,
        }
    }

    pub fn replay(mut self, expected: &'a Evidence) -> Self {
        self.expected = Some(expected);
        self
    }

    /// Compare an explicit desktop recheck with the last saved check of the
    /// same task. Read no file paths from the receipt. Unreadable receipts and
    /// previous partial results cannot certify any layer.
    pub fn check_saved(&self, cancel: &CancellationToken) -> Result<Report, String> {
        cancel.check()?;
        let path = self.terrain.cache_dir().join(RECEIPT);
        let previous = File::open(path).ok().and_then(|file| {
            // Three raster layers per probe, with a generous encoding allowance.
            const LIMIT: u64 = 1024 * offline_task::MAX_PLAN_PROBES as u64;
            if file.metadata().ok()?.len() > LIMIT {
                return None;
            }
            serde_json::from_reader::<_, Evidence>(std::io::BufReader::new(file.take(LIMIT))).ok()
        });
        let bytes = serde_json::to_vec(self.task).map_err(|e| e.to_string())?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        if let Some(evidence) =
            previous.filter(|e| e.schema == SCHEMA && e.requirements_sha256 == digest)
        {
            let replay = OfflineAreaManifest {
                expected: Some(&evidence),
                ..*self
            };
            verify_offline(&replay, cancel)
        } else {
            verify_offline(self, cancel)
        }
    }

    fn identity(&self) -> Result<String, String> {
        let mut config = self.terrain.config();
        // Turning Work Offline on is the normal next step after preparation.
        config.downloads_offline = true;
        let bytes = serde_json::to_vec(&(
            "terrain-v2/worldpop-2020-constrained",
            self.terrain.cache_dir(),
            config,
            self.cover.cache_dir(),
            self.cover.worldcover_sources(),
            crate::engine::landcover::WORLDCOVER_MAPPING_VERSION,
            crate::engine::landcover::CLCPLUS_MAPPING_VERSION,
            self.population.cache_dir(),
            self.population.source_identity(),
            crate::engine::propagation::settings(),
        ))
        .map_err(|e| e.to_string())?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

/// Worker-only. Always reopen rasters and decode the requested blocks, even if
/// the last check succeeded and the in-process cache counters are unchanged.
pub fn verify_offline(
    area: &OfflineAreaManifest<'_>,
    cancel: &CancellationToken,
) -> Result<OfflineReadiness, String> {
    cancel.check()?;
    if area.expected.is_some_and(|e| e.schema != SCHEMA) {
        return Err("Unsupported offline manifest version. Check again.".into());
    }
    read_only(cancel, || files::capture(|| inspect(area, cancel)))
}

fn inspect(area: &OfflineAreaManifest<'_>, cancel: &CancellationToken) -> Result<Report, String> {
    let task = area.task;
    let source_identity = area.identity()?;
    let cache_generation = generation(task);
    let mut config = area.terrain.config();
    config.downloads_offline = true;
    config.assume_missing_glo30_tiles_are_ocean = false;
    let terrain =
        TerrainManager::with_config_prepared(Some(area.terrain.cache_dir().into()), config);
    let cover = LandCoverManager::new(Some(area.cover.cache_dir().into()));
    let population = area.population.fresh_reader();
    let mut files = Files::default();
    let mut report = offline_task::check_inner(
        task,
        &terrain,
        &cover,
        &area.cover.worldcover_sources(),
        &population,
        cancel,
        &mut files,
    )?;
    let mut expected_files = files.digest(cancel)?;
    report.observations.finish(&mut expected_files);
    let changed = source_identity != area.identity()?
        || cache_generation != generation(task)
        || !area.revisions.0.is_multiple_of(2)
        || !area.revisions.1.is_multiple_of(2)
        || area.revisions
            != (
                area.terrain.configuration_revision(),
                area.cover.worldcover_configuration_revision(),
                area.population.source_identity(),
            );
    let mut layers = BTreeMap::new();
    for row in &mut report.rows {
        let stale = changed
            || area.expected.is_some_and(|previous| {
                previous.requirements_sha256 != report.requirements_sha256
                    || previous.source_identity != source_identity
                    || (row.status == Status::Ready
                        && previous.layers.get(&row.dataset) == Some(&State::Verified)
                        && !previous
                            .expected_files
                            .iter()
                            .filter(|f| f.layer == row.dataset)
                            .eq(expected_files.iter().filter(|f| f.layer == row.dataset)))
            });
        let state = if stale {
            row.status = Status::Partial;
            row.note = "Sources, task or files changed. Check this task from disk again.".into();
            State::Stale
        } else {
            match row.status {
                Status::Ready => State::Verified,
                Status::Capped | Status::Unsupported => State::Unknown,
                Status::Missing | Status::Partial => State::Incomplete,
            }
        };
        layers.insert(row.dataset.clone(), state);
    }
    report.ready = report
        .rows
        .iter()
        .all(|r| r.optional || r.status == Status::Ready);
    report.verification = Some(Evidence {
        schema: SCHEMA,
        requirements_sha256: report.requirements_sha256.clone(),
        source_identity,
        cache_generation,
        expected_files,
        layers,
    });
    cancel.check()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::{Evidence, OfflineAreaManifest, State, verify_offline};
    use crate::engine::{
        download_tracker as tracker,
        landcover::LandCoverManager,
        population::PopulationManager,
        source_health::TEST_REQUESTS,
        terrain::{TerrainManager, TerrainManagerConfig},
    };
    use crate::offline_task::{self, Geometry, Point, Requirements};
    use std::path::Path;
    use std::sync::atomic::Ordering::Relaxed;
    use tiff::{
        encoder::{TiffEncoder, colortype::Gray32Float},
        tags::Tag,
    };

    const DEM: &str = "terrain/glo30/Copernicus_DSM_COG_10_N47_00_W123_00_DEM.tif";
    const POP: &str = "population/usa_ppp_2020_UNadj_constrained.tif";
    const A: Point = Point {
        lat: 47.5,
        lon: -122.5,
    };
    const B: Point = Point {
        lat: 47.5,
        lon: -122.499,
    };

    fn raster(path: &Path, value: f32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let (size, scale, west, north) = if path.ends_with(POP) {
            (128, 0.00025f64, -122.516, 47.516)
        } else {
            (4, 0.25, -123.0, 48.0)
        };
        let mut image = encoder.new_image::<Gray32Float>(size, size).unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[scale, scale, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0.0f64, 0.0, 0.0, west, north, 0.0][..],
            )
            .unwrap();
        image
            .write_data(&vec![value; (size * size) as usize])
            .unwrap();
    }

    fn managers(root: &Path) -> (TerrainManager, LandCoverManager, PopulationManager) {
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_gedtm30: false,
            enable_glo30: true,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        };
        (
            TerrainManager::with_config_prepared(Some(root.join("terrain")), config),
            LandCoverManager::new(Some(root.join("cover"))),
            PopulationManager::new(Some(root.join("population"))),
        )
    }

    fn link() -> Requirements {
        Requirements {
            geometry: Geometry::Links {
                pairs: vec![[A, B]],
                spacing_m: 30.,
            },
            land_cover: false,
            population: true,
            ..Default::default()
        }
    }

    // Isolate the entire Rayon pool from simultaneous provider tests.
    fn run_in_child() -> bool {
        const CHILD: &str = "RIDGECAST_OFFLINE_COUNTER_CHILD";
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        if std::env::var(CHILD).as_deref() == Ok(test) {
            return false;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, test)
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        true
    }

    #[test]
    fn offline_cold_replay_worker_positive_control() {
        if run_in_child() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        rayon::spawn(move || {
            // Stop at admission, before any network operation.
            let _attempt = crate::engine::source_health::Source::new(
                "offline fixture",
                "https://fixture.invalid",
            )
            .admit();
            tx.send(()).unwrap();
        });
        rx.recv().unwrap();
        assert_eq!(TEST_REQUESTS.load(Relaxed), 1);
    }

    #[test]
    fn offline_cold_replay_replacement_before_first_probe() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(POP);
        raster(&path, 0.);
        let (_, _, population) = managers(temp.path());
        let cancel = super::CancellationToken::default();
        super::read_only(&cancel, || {
            super::files::capture(|| {
                assert!(population.load_cached_country("USA"));
                let original = std::fs::metadata(&path).unwrap();
                let replacement = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
                replacement.as_file().set_len(original.len()).unwrap();
                replacement
                    .as_file()
                    .set_modified(original.modified().unwrap())
                    .unwrap();
                std::fs::rename(&path, temp.path().join("retired.tif")).unwrap();
                replacement.persist(&path).unwrap();
                assert_eq!(
                    population.population_density_at_point(A.lat, A.lon),
                    Some(0.)
                );
                let mut files = super::Files::default();
                files.record("population", path);
                assert!(files.digest(&cancel).is_err());
            })
        });
    }

    #[test]
    fn offline_cold_replay_crop_failures_preserve_other_layers_and_fallback() {
        use crate::engine::local_raster::{RasterRole, import};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cancel = super::CancellationToken::default();
        raster(&root.join(DEM), 125.);
        raster(&root.join(POP), 0.);
        let (terrain, cover, population) = managers(root);
        let crops = [(-123., 10), (-123., 80), (20., 10)].map(|(west, class)| {
            let path = root.join("crop.tif");
            let mut encoder = TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
            let mut img = encoder
                .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
                .unwrap();
            img.encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.5, 0.5, 0.][..])
                .unwrap();
            img.encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., west, 48., 0.][..])
                .unwrap();
            img.encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                    ][..],
                )
                .unwrap();
            img.write_data(&[class; 4]).unwrap();
            drop(encoder);
            import(
                &path,
                root,
                RasterRole::EsaWorldCover2021,
                "categorical",
                "fixture",
                &cancel,
            )
            .unwrap()
            .source
        });
        cover.configure_worldcover(&crops, &cancel).unwrap();
        let task = Requirements {
            land_cover: true,
            ..link()
        };
        let check = || offline_task::check(&task, &terrain, &cover, &population, &cancel).unwrap();
        std::fs::remove_file(&crops[2].cached_path).unwrap();
        let row = |report: &super::Report| {
            report
                .rows
                .iter()
                .find(|row| row.dataset == "categorical_land_cover")
                .unwrap()
                .clone()
        };
        let outside = check();
        assert!(
            outside.ready && row(&outside).preparation_issue.is_none(),
            "{outside:?}"
        );
        std::fs::remove_file(&crops[0].cached_path).unwrap();
        let fallback = check();
        assert!(
            fallback.ready && row(&fallback).preparation_issue.is_some(),
            "{fallback:?}"
        );
        std::fs::remove_file(&crops[1].cached_path).unwrap();
        let incomplete = check();
        assert!(
            row(&incomplete)
                .preparation_issue
                .unwrap()
                .contains("Restore")
        );
        let proof = incomplete.verification.unwrap();
        assert_eq!(proof.layers["categorical_land_cover"], State::Incomplete);
        assert_eq!(proof.layers["terrain"], State::Verified);
        assert_eq!(proof.layers["population"], State::Verified);
    }

    #[test]
    fn offline_cold_replay() {
        if run_in_child() {
            return;
        }
        let _scope = tracker::TestOfflineScope::new();
        tracker::set_offline(true);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        raster(&root.join(DEM), 125.);
        raster(&root.join(POP), 0.);
        let (terrain, cover, pop) = managers(root);
        assert!(pop.load_cached_country("USA"));
        assert_eq!(pop.population_density_at_point(A.lat, A.lon), Some(0.));
        terrain.get_elevation_sample_cached_worker(A.lat, A.lon);
        let check = |t, c, p| offline_task::check(&link(), t, c, p, &Default::default()).unwrap();
        let before = check(&terrain, &cover, &pop);
        assert!(before.ready, "{before:?}");
        std::fs::remove_file(root.join(POP)).unwrap();
        let (fresh, fresh_cover, fresh_pop) = managers(root);
        let cold = check(&fresh, &fresh_cover, &fresh_pop);
        assert!(!cold.ready);
        let proof = cold.verification.unwrap();
        assert_eq!(proof.layers["terrain"], State::Verified);
        assert_eq!(proof.layers["population"], State::Incomplete);
        let complete = check(&terrain, &cover, &pop).ready;
        let http_attempts = TEST_REQUESTS.load(Relaxed);
        assert_eq!((complete, http_attempts), (false, 0));
        raster(&root.join(POP), 3.);
        pop.prepare_country("USA");
        assert!(pop.population_density_at_point(A.lat, A.lon).unwrap() > 0.);
        assert_eq!(TEST_REQUESTS.load(Relaxed), 0);
    }

    #[test]
    fn offline_cold_replay_replacement_corruption_and_restoration() {
        let _scope = tracker::TestOfflineScope::new();
        tracker::set_offline(true);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dem = root.join(DEM);
        raster(&dem, 125.);
        let (terrain, cover, pop) = managers(root);
        let mut task = link();
        task.population = false;
        let token = super::CancellationToken::default();
        let before = offline_task::check(&task, &terrain, &cover, &pop, &token).unwrap();
        assert!(before.ready);
        let proof: Evidence =
            serde_json::from_slice(&serde_json::to_vec(&before.verification.unwrap()).unwrap())
                .unwrap();
        proof.persist(&terrain, &token).unwrap();
        assert!(!proof.layers.contains_key("population"));
        assert_eq!(proof.expected_files.len(), 1);
        let manifest = OfflineAreaManifest::new(&task, &terrain, &cover, &pop).replay(&proof);
        let state = || {
            verify_offline(&manifest, &token)
                .unwrap()
                .verification
                .unwrap()
                .layers["terrain"]
        };
        let bytes = std::fs::read(&dem).unwrap();
        raster(&dem, 135.);
        assert_eq!(state(), State::Stale);
        let (restarted, cover2, pop2) = managers(root);
        let replay = OfflineAreaManifest::new(&task, &restarted, &cover2, &pop2)
            .check_saved(&token)
            .unwrap();
        assert!(!replay.ready);
        for bad in [&bytes[..bytes.len() / 2], b"broken raster".as_slice()] {
            std::fs::write(&dem, bad).unwrap();
            assert_eq!(state(), State::Incomplete);
            assert_eq!(std::fs::read(&dem).unwrap(), bad);
        }
        let mut wrong = bytes.clone();
        let index = wrong
            .windows(8)
            .position(|w| w == (-123.0f64).to_le_bytes())
            .unwrap();
        wrong[index..index + 8].copy_from_slice(&(-133.0f64).to_le_bytes());
        std::fs::write(&dem, wrong).unwrap();
        assert!(
            !offline_task::check(&task, &terrain, &cover, &pop, &token)
                .unwrap()
                .ready
        );
        std::fs::write(&dem, bytes).unwrap();
        assert_eq!(state(), State::Verified);
        let mut settings = restarted.config();
        settings.glo30_vertical_offset_m = 3.;
        restarted.update_config(settings);
        let replay = OfflineAreaManifest::new(&task, &restarted, &cover2, &pop2)
            .check_saved(&token)
            .unwrap();
        assert_eq!(replay.verification.unwrap().layers["terrain"], State::Stale);
        let mut changed = task.clone();
        changed.max_probes -= 1;
        assert!(
            !verify_offline(
                &OfflineAreaManifest::new(&changed, &terrain, &cover, &pop).replay(&proof),
                &token
            )
            .unwrap()
            .ready
        );
        let alternate = root.join("other");
        raster(&alternate.join(DEM), 125.);
        let (other, _, _) = managers(&alternate);
        assert!(
            !verify_offline(
                &OfflineAreaManifest::new(&task, &other, &cover, &pop).replay(&proof),
                &token
            )
            .unwrap()
            .ready
        );
        token.cancel();
        assert!(verify_offline(&manifest, &token).is_err());
    }

    #[test]
    fn offline_cold_replay_area_and_incomplete_block() {
        let _scope = tracker::TestOfflineScope::new();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dem = root.join(DEM);
        raster(&dem, 90.);
        let (terrain, cover, population) = managers(root);
        let token = super::CancellationToken::default();
        let bounds = crate::engine::terrain::RasterBounds {
            west: -122.51,
            east: -122.49,
            north: 47.51,
            south: 47.49,
        };
        assert_eq!(
            terrain.inspect_provider_tiles(bounds, true),
            (0, false, true)
        );
        std::fs::write(&dem, b"not TIFF").unwrap();
        assert_eq!(
            terrain.inspect_provider_tiles(bounds, true),
            (1, false, true)
        );
        raster(&dem, 90.);
        let pop_file = root.join(POP);
        raster(&pop_file, 0.);
        let mut raw = std::fs::read(&pop_file).unwrap();
        // Preserve the IFD and dimensions, point only the strip outside the file.
        let ifd = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(raw[ifd..ifd + 2].try_into().unwrap()) as usize;
        let offset = raw[ifd + 2..]
            .as_chunks_mut::<12>()
            .0
            .iter_mut()
            .take(count)
            .find(|entry| u16::from_le_bytes(entry[..2].try_into().unwrap()) == 273)
            .unwrap();
        offset[8..].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&pop_file, raw).unwrap();
        assert!(population.load_cached_country("USA"));
        let check = |task: &Requirements| {
            offline_task::check(task, &terrain, &cover, &population, &token).unwrap()
        };
        let report = check(&link());
        assert!(!report.ready);
        assert_eq!(
            report.verification.unwrap().layers["population"],
            State::Incomplete
        );
        let capped = check(&Requirements {
            max_probes: 1,
            ..link()
        });
        assert_eq!(
            capped.verification.unwrap().layers["terrain"],
            State::Unknown
        );
    }

    #[test]
    fn offline_cold_replay_link_coverage_and_service() {
        if run_in_child() {
            return;
        }
        use crate::{
            analysis::{
                fixtures::{SnapshotBuilder, any_link},
                jobs::CancellationToken,
                population_weights::ServiceGrid,
                service::{ServiceInputs, ServiceScenario, calculate_failure_impact},
            },
            coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy},
            engine::{
                coverage_cache::CoverageCache, landcover::LandCoverConfig,
                propagation::PropagationSettings,
            },
            graph::{models::NodeProfile, routing::MeshNetwork},
            jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake},
        };
        use std::sync::{Arc, Mutex, atomic::AtomicU64, mpsc::sync_channel};
        let _scope = tracker::TestOfflineScope::new();
        tracker::set_offline(true);
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        raster(&root.join(DEM), 125.);
        raster(&root.join(POP), 0.);
        let node = |id, p: Point| {
            NodeProfile {
                id,
                lat: p.lat,
                lon: p.lon,
                coverage_resolution_m: 250.,
                ..Default::default()
            }
            .resolve(None)
        };
        let config = LandCoverConfig {
            enabled: false,
            ..Default::default()
        };
        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.land_cover_blobs = false;
        propagation.itm_dsm.link_corridors = false;
        let source = node(1, A);
        let target = node(2, B);
        let (terrain, cover, population) = managers(root);
        let request = Requirements {
            geometry: Geometry::Coverage {
                centers: vec![A],
                range_m: 500.,
                source_ranges_m: vec![],
                resolution_m: 250.,
            },
            ..link()
        };
        let report =
            offline_task::check(&request, &terrain, &cover, &population, &Default::default())
                .unwrap();
        assert!(report.ready, "{report:?}");
        let path = crate::link_path::evaluate_link_along_path(
            &MeshNetwork::new(),
            &terrain,
            &cover,
            &config,
            &source,
            &target,
            &propagation,
        );
        assert!(!path.is_empty() && path.iter().all(|(_, margin)| margin.is_finite()));

        let (terrain, cover, _) = managers(root);
        let run = CoverageRun {
            shared_surface_context: Default::default(),
            nodes: vec![source],
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Recompute,
            test_node: target,
            mode: CoverageMode::TwoWayCoverage,
            merge_mode: CoverageMergeMode::BestUnit,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 146.,
            snr_threshold: -1000.,
            best_unit_threshold: -1000.,
            snr_good: 20.,
            snr_fair: 10.,
            snr_marginal: -1000.,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.,
            range_m: 500.,
            angular_resolution_deg: 10.,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: config,
            propagation,
            ambient_noise: Default::default(),
            terrain: Arc::new(terrain),
            land_cover: Arc::new(cover),
            cache: Arc::new(Mutex::new(CoverageCache::new(root))),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };
        let (tx, rx) = sync_channel(4);
        let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
        let mut cells = Vec::new();
        let mut finished = false;
        for update in rx {
            cells.extend(update.hexes);
            finished |= update.is_finished;
        }
        worker.join().unwrap();
        assert!(finished && !cells.is_empty());
        assert!(cells.iter().all(|c| !c.unavailable_offline));
        let cancel = CancellationToken::new();
        assert!(population.load_cached_country("USA"));
        let snapshot = SnapshotBuilder::with_nodes(2).backbone(1).build();
        let grid = ServiceGrid::build(&cells, &snapshot, &any_link(), Some(&population), &cancel)
            .unwrap()
            .unwrap();
        let impact = calculate_failure_impact(
            1,
            vec![],
            &ServiceInputs {
                facilities: None,
                scenario: ServiceScenario {
                    baseline_connected: &[false, true],
                    surviving_connected: &[false, false],
                },
                coverage_index: Some(&grid.index),
                population: grid.population.as_ref(),
                include_redundancy: false,
            },
            &cancel,
        )
        .unwrap();
        assert!(impact.coverage_cells_lost.unwrap() > 0);
        assert_eq!(impact.population_lost, Some(0.));
        assert_eq!(TEST_REQUESTS.load(Relaxed), 0);
    }
}
