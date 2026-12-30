use super::*;
use crate::engine::local_raster::{LocalRaster, RasterRole};
use std::cell::Cell;

#[test]
fn site_scan_fork_keeps_source_configuration_when_application_changes() {
    let directory = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(directory.path().into()),
        TerrainManagerConfig::default(),
    );
    let original = serde_json::to_value(manager.config()).unwrap();
    let frozen = manager.fork_for_site_scan();
    let mut edited = manager.config();
    edited.enable_glo30 = !edited.enable_glo30;
    edited.tile_cache_budget_mb = 8192;
    manager.update_config(edited);
    assert_eq!(serde_json::to_value(frozen.config()).unwrap(), original);
    assert_ne!(serde_json::to_value(manager.config()).unwrap(), original);
}

/// Per-thread tally of deep `TerrainManagerConfig` copies, fed by `record_owned_clone` (called
/// from the owned-config API under test). Tests assert warm paths leave it at zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CopyWork {
    clones: usize,
    owned_buffers: usize,
    payload_bytes: usize,
}
thread_local! { static COPY_WORK: Cell<CopyWork> = const { Cell::new(CopyWork { clones:0, owned_buffers:0, payload_bytes:0 }) }; }
/// Records one owned clone and asserts every non-empty buffer was really copied (distinct
/// pointer), not shared, so a regression to sharing cannot hide as a "free" copy.
pub(super) fn record_owned_clone(source: &TerrainManagerConfig, copied: &TerrainManagerConfig) {
    fn buffer<T>(a: &[T], b: &[T], work: &mut CopyWork) {
        if !a.is_empty() {
            assert_ne!(
                a.as_ptr(),
                b.as_ptr(),
                "owned API must copy each nonempty buffer"
            );
            work.owned_buffers += 1;
            work.payload_bytes += std::mem::size_of_val(a);
        }
    }
    let mut work = COPY_WORK.get();
    work.clones += 1;
    for (a, b) in [
        (&source.us3dep_s3_mirrors, &copied.us3dep_s3_mirrors),
        (&source.glo30_mirrors, &copied.glo30_mirrors),
    ] {
        buffer(a, b, &mut work);
        for (a, b) in a.iter().zip(b) {
            buffer(a.label.as_bytes(), b.label.as_bytes(), &mut work);
            buffer(
                a.url_template.as_bytes(),
                b.url_template.as_bytes(),
                &mut work,
            );
        }
    }
    buffer(
        &source.local_dem_sources,
        &copied.local_dem_sources,
        &mut work,
    );
    for (a, b) in source
        .local_dem_sources
        .iter()
        .zip(&copied.local_dem_sources)
    {
        for (a, b) in [
            (&a.sha256, &b.sha256),
            (&a.name, &b.name),
            (&a.vertical_units, &b.vertical_units),
            (&a.vertical_datum, &b.vertical_datum),
        ] {
            buffer(a.as_bytes(), b.as_bytes(), &mut work);
        }
        for (a, b) in [
            (&a.original_path, &b.original_path),
            (&a.cached_path, &b.cached_path),
        ] {
            buffer(
                a.as_os_str().as_encoded_bytes(),
                b.as_os_str().as_encoded_bytes(),
                &mut work,
            );
        }
    }
    COPY_WORK.set(work);
}
/// Returns and resets this thread's tally.
fn take_work() -> CopyWork {
    COPY_WORK.replace(CopyWork::default())
}
/// Writes a 2x2 float GeoTIFF with 0.1 degree pixels whose north-west corner is (48N, 123W),
/// in WGS84 geographic coordinates (so lookups near 47.95N, 122.95W hit the first pixel).
fn write_fixture(path: &Path, pixels: &[f32]) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let mut file = std::fs::File::create(path).unwrap();
    let mut encoder = TiffEncoder::new(&mut file).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
    image
        .encoder()
        .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.0][..])
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, -123.0, 48.0, 0.0][..],
        )
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::GeoKeyDirectoryTag,
            &[
                1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
            ][..],
        )
        .unwrap();
    image.write_data(pixels).unwrap();
}

#[test]
fn link_cache_worker_does_not_sample_resident_deleted_or_replaced_disk_tiles() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("3dep13")).unwrap();
    let path = root.path().join("3dep13/USGS_13_n48w123.tif");
    write_fixture(&path, &[100.0; 4]);
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            ..Default::default()
        },
    );
    assert_eq!(manager.get_elevation_blocking(47.95, -122.95), 100.0);
    write_fixture(&path, &[200.0; 4]);
    let fresh = manager.fork_for_link_cache();
    assert_eq!(
        fresh.get_elevation_blocking(47.95, -122.95),
        200.0,
        "cacheable calculations must use the current disk generation"
    );
    std::fs::remove_file(path).unwrap();
    let missing = manager.fork_for_link_cache();
    assert_eq!(
        missing.get_elevation_sample_blocking(47.95, -122.95).source,
        ElevationSource::Fallback
    );
}
/// A manager that is offline with every network source disabled and only the imported local
/// DEM (from `write_fixture`) enabled, so elevations come solely from `pixels`.
fn fixture(root: &Path, pixels: &[f32]) -> (TerrainManager, LocalRaster) {
    let path = root.join("local-survey.tif");
    write_fixture(&path, pixels);
    let raster = crate::engine::local_raster::import(
        &path,
        root,
        RasterRole::BareEarthDem,
        "metres",
        "local datum",
        &Default::default(),
    )
    .unwrap();
    let config = TerrainManagerConfig {
        local_dem_sources: vec![raster.source.clone()],
        enable_3dep: false,
        enable_3dep_s3_mirror: false,
        enable_glo30: false,
        enable_legacy_skadi_fallback: false,
        downloads_offline: true,
        ..Default::default()
    };
    let manager = TerrainManager::with_config_prepared(Some(root.to_owned()), config);
    assert!(
        manager
            .restore_local_sources(&Default::default())
            .is_empty()
    );
    (manager, raster)
}
#[test]
fn warm_local_profiles_and_point_paths_make_no_deep_config_copies() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, raster) = fixture(root.path(), &[120.0, 140.0, 160.0, 180.0]);
    let initial = manager.get_elevation_sample_blocking(47.95, -122.95);
    assert_eq!(initial.elevation_m.to_bits(), 120.0f64.to_bits());
    assert_eq!(initial.source, ElevationSource::LocalDem);
    take_work();
    let count = 1024;
    let samples = manager.generate_profile_samples(47.95, -122.95, 47.85, -122.85, count, None, 1);
    for (i, sample) in samples.iter().enumerate() {
        let t = i as f64 / (count - 1) as f64;
        let lat = 47.95 + (47.85 - 47.95) * t;
        let lon = -122.95 + (-122.85 + 122.95) * t;
        let expected = raster.elevation(lat, lon).unwrap();
        assert_eq!(sample.source, ElevationSource::LocalDem);
        assert_eq!(sample.elevation_m.to_bits(), expected.to_bits());
        let cached = manager.get_elevation_sample_cached_worker(lat, lon);
        assert_eq!(cached.source, sample.source);
        assert_eq!(cached.elevation_m.to_bits(), expected.to_bits());
        assert_eq!(
            manager.get_elevation_cached_only(lat, lon).to_bits(),
            expected.to_bits()
        );
    }
    assert_eq!(samples.len(), count);
    let work = take_work();
    println!(
        "actual warm local sampling: {} samples/read paths, deep copies={}, distinct owned buffer copies={}, copied payload bytes={}",
        count * 3,
        work.clones,
        work.owned_buffers,
        work.payload_bytes
    );
    assert_eq!(work, CopyWork::default());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateStage {
    Odd,
    OfflineApplied,
    ProvidersApplied,
    Published,
    Even,
}
// Thread-local test hooks fired from inside the config-update, fetch and snapshot paths so
// tests can observe ordering at exact points; `ResetHooks` clears them when a test ends.
type UpdateHook = Box<dyn FnMut(UpdateStage, &TerrainManager)>;
type SnapshotHook = Box<dyn FnMut(&Arc<TerrainManagerConfig>)>;
thread_local! {
    static UPDATE_HOOK: std::cell::RefCell<Option<UpdateHook>> = const { std::cell::RefCell::new(None) };
    static FETCH_HOOK: std::cell::RefCell<Option<SnapshotHook>> = const { std::cell::RefCell::new(None) };
    static SNAPSHOT_HOOK: std::cell::RefCell<Option<SnapshotHook>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn record_update(stage: UpdateStage, manager: &TerrainManager) {
    UPDATE_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(stage, manager);
        }
    });
}
pub(super) fn record_fetch(config: &Arc<TerrainManagerConfig>) {
    FETCH_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(config);
        }
    });
}
pub(super) fn record_snapshot(config: &Arc<TerrainManagerConfig>) {
    SNAPSHOT_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(config);
        }
    });
}
struct ResetHooks;
impl Drop for ResetHooks {
    fn drop(&mut self) {
        UPDATE_HOOK.with_borrow_mut(|h| *h = None);
        FETCH_HOOK.with_borrow_mut(|h| *h = None);
        SNAPSHOT_HOOK.with_borrow_mut(|h| *h = None);
    }
}
#[test]
fn public_owned_config_and_serde_stay_independent_from_shared_snapshots() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, _) = fixture(root.path(), &[1.0; 4]);
    let first = manager.config_snapshot();
    let second = manager.config_snapshot();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(
        first.local_dem_sources.as_ptr(),
        second.local_dem_sources.as_ptr()
    );
    assert_eq!(first.glo30_mirrors.as_ptr(), second.glo30_mirrors.as_ptr());
    let expected = serde_json::to_value(&*first).unwrap();
    take_work();
    let mut owned = manager.config();
    let work = take_work();
    assert_eq!(work.clones, 1, "public getter intentionally deep-copies");
    assert!(work.owned_buffers > 3);
    assert_eq!(serde_json::to_value(&owned).unwrap(), expected);
    owned.local_dem_sources[0].name = "edited by caller".into();
    owned.glo30_mirrors[0].url_template = "https://example.invalid/changed".into();
    owned.us3dep_s3_mirrors.reverse();
    owned.local_dem_first = false;
    assert_eq!(
        serde_json::to_value(&*manager.config_snapshot()).unwrap(),
        expected
    );
    let restored: TerrainManagerConfig = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), expected);
    let mut legacy = serde_json::to_value(TerrainManagerConfig::default()).unwrap();
    for key in [
        "local_dem_sources",
        "local_dem_first",
        "enable_3dep_s3_mirror",
        "us3dep_s3_mirrors",
        "glo30_mirrors",
        "ask_to_enable_missing_terrain",
        "max_concurrent_downloads",
        "tile_cache_budget_mb",
        "downloads_offline",
    ] {
        legacy.as_object_mut().unwrap().remove(key);
    }
    let restored: TerrainManagerConfig = serde_json::from_value(legacy).unwrap();
    assert_eq!(
        serde_json::to_value(restored).unwrap(),
        serde_json::to_value(TerrainManagerConfig::default()).unwrap()
    );
}
#[test]
fn updates_preserve_publication_order_revisions_and_prior_values() {
    use crate::engine::download_tracker::{self, DownloadControlState};
    let _offline = download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, _) = fixture(root.path(), &[120.0; 4]);
    let old = manager.config_snapshot();
    let old_json = serde_json::to_value(&*old).unwrap();
    let mut next = manager.config();
    next.local_dem_sources[0].vertical_offset_m = 7.5;
    next.glo30_mirrors[0].label = "changed equal-length mirror list".into();
    next.us3dep_s3_mirrors.reverse();
    next.downloads_offline = false;
    let next_json = serde_json::to_value(&next).unwrap();
    let stages = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = stages.clone();
    let old_expected = old_json.clone();
    let new_expected = next_json.clone();
    let _reset = ResetHooks;
    UPDATE_HOOK.with_borrow_mut(|h| {
        *h = Some(Box::new(move |stage, manager| {
            observed.lock().unwrap().push(stage);
            assert_eq!(
                manager.configuration_revision(),
                if stage == UpdateStage::Even { 2 } else { 1 }
            );
            let current = serde_json::to_value(&*manager.config_snapshot()).unwrap();
            assert_eq!(
                current,
                if matches!(stage, UpdateStage::Published | UpdateStage::Even) {
                    new_expected.clone()
                } else {
                    old_expected.clone()
                }
            );
            assert_eq!(
                download_tracker::control_state(),
                if stage == UpdateStage::Odd {
                    DownloadControlState::Offline
                } else {
                    DownloadControlState::Running
                }
            );
        }))
    });
    manager.update_config(next);
    assert_eq!(
        *stages.lock().unwrap(),
        vec![
            UpdateStage::Odd,
            UpdateStage::OfflineApplied,
            UpdateStage::ProvidersApplied,
            UpdateStage::Published,
            UpdateStage::Even
        ]
    );
    UPDATE_HOOK.with_borrow_mut(|h| *h = None);
    let current = manager.config_snapshot();
    assert!(!Arc::ptr_eq(&old, &current));
    assert_eq!(serde_json::to_value(&*old).unwrap(), old_json);
    assert_eq!(serde_json::to_value(&*current).unwrap(), next_json);
    assert_eq!(
        manager
            .get_elevation_sample_cached_worker(47.95, -122.95)
            .elevation_m
            .to_bits(),
        127.5f64.to_bits()
    );
    let revision = manager.configuration_revision();
    manager.set_downloads_offline(true);
    let offline = manager.config_snapshot();
    assert!(offline.downloads_offline);
    assert!(
        !current.downloads_offline,
        "retained snapshot must not be mutated by Offline"
    );
    assert!(!Arc::ptr_eq(&current, &offline));
    assert_eq!(
        manager.configuration_revision(),
        revision + 2,
        "the offline shortcut bumps the revision like update_config (odd, then even)"
    );
    assert_eq!(
        download_tracker::control_state(),
        DownloadControlState::Offline
    );
    manager.update_config(manager.config());
    assert_eq!(manager.configuration_revision(), 6);
}
#[test]
fn prepared_root_replacement_keeps_manager_snapshot_and_local_source_identity() {
    use crate::engine::download_tracker::{self, DownloadControlState};
    let _offline = download_tracker::TestOfflineScope::new();
    let first_root = tempfile::tempdir().unwrap();
    let second_root = tempfile::tempdir().unwrap();
    let (first, _) = fixture(first_root.path(), &[120.0; 4]);
    let first_config = first.config_snapshot();
    let (second, second_raster) = fixture(second_root.path(), &[240.0; 4]);
    let second_config = second.config_snapshot();
    assert_ne!(
        first_config.local_dem_sources[0].sha256,
        second_config.local_dem_sources[0].sha256
    );
    assert_ne!(first.cache_dir(), second.cache_dir());
    assert!(!Arc::ptr_eq(&first_config, &second_config));
    for _ in 0..20 {
        for (manager, z) in [(&first, 120.0f64), (&second, 240.0)] {
            let sample = manager.get_elevation_sample_cached_worker(47.95, -122.95);
            assert_eq!(sample.source, ElevationSource::LocalDem);
            assert_eq!(sample.elevation_m.to_bits(), z.to_bits());
            assert_eq!(
                manager.get_elevation_cached_only(47.95, -122.95).to_bits(),
                z.to_bits()
            );
        }
    }
    let mut replacement = first.config();
    replacement.local_dem_sources = vec![second_raster.source.clone()];
    first.local_source_store().insert(second_raster).unwrap();
    first.update_config(replacement);
    assert_eq!(
        first
            .get_elevation_sample_cached_worker(47.95, -122.95)
            .elevation_m,
        240.0
    );
    assert_eq!(
        first_config.local_dem_sources[0]
            .cached_path
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
        first_root.path()
    );
    assert_eq!(
        second_config.local_dem_sources[0]
            .cached_path
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
        second_root.path()
    );
    let mut prepared_config = second.config();
    prepared_config.downloads_offline = false;
    let prepared =
        TerrainManager::with_config_prepared(Some(second_root.path().to_owned()), prepared_config);
    assert_eq!(
        download_tracker::control_state(),
        DownloadControlState::Offline,
        "prepared roots cannot activate global policy"
    );
    prepared.activate_runtime_config();
    assert_eq!(
        download_tracker::control_state(),
        DownloadControlState::Running
    );
    first.activate_runtime_config();
    assert_eq!(
        download_tracker::control_state(),
        DownloadControlState::Offline
    );
    assert_eq!(
        second
            .get_elevation_sample_cached_worker(47.95, -122.95)
            .elevation_m,
        240.0
    );
}
/// Seeds the dynamic-3DEP cache with a constant 2x2 tile covering the tile that contains
/// (47.95, -122.95) under `config`'s resolution settings, so no network fetch is needed.
fn write_dynamic_tile(manager: &TerrainManager, config: &TerrainManagerConfig, value: f32) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let key = manager.inner.us3dep.three_dep_key(47.95, -122.95, config);
    let b = manager.inner.us3dep.three_dep_bounds_for_key(key, config);
    let path = manager.cache_dir().join("3dep").join(format!(
        "3dep_v2_{:.5}_{:.5}_{:.5}_{:.5}.tif",
        b.west, b.south, b.east, b.north
    ));
    let mut file = std::fs::File::create(path).unwrap();
    let mut encoder = TiffEncoder::new(&mut file).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelPixelScaleTag,
            &[b.width_degrees() / 2.0, b.height_degrees() / 2.0, 0.0][..],
        )
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, b.west, b.north, 0.0][..],
        )
        .unwrap();
    image.write_data(&[value; 4]).unwrap();
}
#[test]
fn dynamic_fetch_owns_old_snapshot_and_does_not_block_config_update() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_owned()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    let old = manager.config_snapshot();
    write_dynamic_tile(&manager, &old, 120.0);
    let mut next = manager.config();
    next.three_dep_target_resolution_m = 9.0;
    next.three_dep_vertical_offset_m = 7.5;
    write_dynamic_tile(&manager, &next, 240.0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let worker_manager = manager.clone();
    let worker = std::thread::spawn(move || {
        let _reset = ResetHooks;
        FETCH_HOOK.with_borrow_mut(|h| {
            *h = Some(Box::new(move |snapshot| {
                entered_tx.send(snapshot.clone()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            }))
        });
        take_work();
        let sample = worker_manager.get_elevation_sample_cached_worker(47.95, -122.95);
        (sample, take_work())
    });
    let captured = entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        Arc::ptr_eq(&old, &captured),
        "real local fetch must retain the manager's snapshot allocation"
    );
    let updating = manager.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let updater = std::thread::spawn(move || {
        updating.update_config(next);
        done_tx.send(()).unwrap();
    });
    let updated_before_fetch = done_rx.recv_timeout(Duration::from_secs(5));
    resume_tx.send(()).unwrap();
    let (sample, work) = worker.join().unwrap();
    updater.join().unwrap();
    updated_before_fetch.expect("config writer must finish while local fetch retains old config");
    assert_eq!(sample.source, ElevationSource::Us3dep);
    assert_eq!(sample.elevation_m.to_bits(), 120.0f64.to_bits());
    assert_eq!(work, CopyWork::default());
    let current = manager.get_elevation_sample_cached_worker(47.95, -122.95);
    assert_eq!(current.source, ElevationSource::Us3dep);
    assert_eq!(current.elevation_m.to_bits(), 247.5f64.to_bits());
    assert_eq!(old.three_dep_target_resolution_m, 3.0);
    assert_eq!(manager.configuration_revision(), 2);
    let mut disabled = manager.config();
    disabled.enable_3dep = false;
    disabled.fallback_elevation_m = -27.25;
    manager.update_config(disabled);
    let fallback = manager.get_elevation_sample_cached_worker(47.95, -122.95);
    assert_eq!(fallback.source, ElevationSource::Fallback);
    assert_eq!(fallback.elevation_m.to_bits(), (-27.25f64).to_bits());
}
#[test]
fn cached_worker_profile_refreshes_tiles_after_settings_change() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_owned()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    let mut config = manager.config();
    write_dynamic_tile(&manager, &config, 120.0);
    let mut profile = manager.cached_worker_sampler();
    assert_eq!(profile.sample(47.95, -122.95).elevation_m, 120.0);

    config.three_dep_target_resolution_m = 9.0;
    config.three_dep_vertical_offset_m = 7.5;
    write_dynamic_tile(&manager, &config, 240.0);
    manager.update_config(config);
    let sample = profile.sample(47.95, -122.95);
    assert_eq!(sample.source, ElevationSource::Us3dep);
    assert_eq!(sample.elevation_m, 247.5);
}

#[test]
fn cached_worker_profile_prefers_newly_published_primary_tile() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_owned()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: true,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    );
    write_fixture(&root.path().join("3dep13/USGS_13_n48w123.tif"), &[200.0; 4]);
    let mut profile = manager.cached_worker_sampler();
    let sample = profile.sample(47.95, -122.95);
    assert_eq!(sample.source, ElevationSource::Us3depS3);
    assert_eq!(sample.elevation_m, 200.0);

    write_dynamic_tile(&manager, &manager.config(), 120.0);
    let published = manager.get_elevation_sample_blocking(47.95, -122.95);
    assert_eq!(published.source, ElevationSource::Us3dep);
    let sample = profile.sample(47.95, -122.95);
    assert_eq!(sample.source, ElevationSource::Us3dep);
    assert_eq!(sample.elevation_m, 120.0);
}

#[test]
fn running_profile_observes_new_snapshots_at_each_existing_sample_boundary() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, _) = fixture(root.path(), &[120.0; 4]);
    let mut next = manager.config();
    next.local_dem_sources[0].vertical_offset_m = 10.0;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let sampling = manager.clone();
    let worker = std::thread::spawn(move || {
        let _reset = ResetHooks;
        let mut count = 0;
        SNAPSHOT_HOOK.with_borrow_mut(|h| {
            *h = Some(Box::new(move |_| {
                count += 1;
                if count == 32 {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                }
            }))
        });
        take_work();
        let samples =
            sampling.generate_profile_samples(47.95, -122.95, 47.95, -122.95, 64, None, 1);
        (samples, take_work())
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    manager.update_config(next);
    resume_tx.send(()).unwrap();
    let (samples, work) = worker.join().unwrap();
    assert_eq!(samples.len(), 64);
    assert_eq!(work, CopyWork::default());
    for (i, sample) in samples.iter().enumerate() {
        assert_eq!(sample.source, ElevationSource::LocalDem);
        assert_eq!(
            sample.elevation_m.to_bits(),
            if i < 32 {
                120.0f64.to_bits()
            } else {
                130.0f64.to_bits()
            }
        );
    }
}
#[test]
fn profile_cancellation_keeps_existing_ten_sample_check_cadence() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, _) = fixture(root.path(), &[120.0; 4]);
    let cancel = Arc::new(AtomicU64::new(1));
    let flag = cancel.clone();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = count.clone();
    let _reset = ResetHooks;
    SNAPSHOT_HOOK.with_borrow_mut(|h| {
        *h = Some(Box::new(move |_| {
            if observed.fetch_add(1, Ordering::Relaxed) == 16 {
                flag.store(0, Ordering::Relaxed);
            }
        }))
    });
    assert!(
        manager
            .generate_profile_samples(47.95, -122.95, 47.95, -122.95, 64, Some(&cancel), 1)
            .is_empty()
    );
    assert_eq!(count.load(Ordering::Relaxed), 20);
}

#[test]
fn warm_dynamic_provider_paths_share_config_and_preserve_owned_compatibility() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_owned()),
        TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            three_dep_vertical_offset_m: 2.25,
            ..Default::default()
        },
    );
    let owned = manager.config();
    write_dynamic_tile(&manager, &owned, 150.0);
    // A fresh thread makes the first sample exercise the real local fetch, then
    // the same provider's thread-local/cache hits. No global counter or TLS reset.
    std::thread::spawn(move || {
        take_work();
        let cold=manager.get_elevation_sample_blocking(47.95,-122.95);
        assert_eq!(cold.source,ElevationSource::Us3dep);
        assert_eq!(cold.elevation_m.to_bits(),152.25f64.to_bits());
        assert_eq!(take_work(),CopyWork::default(),"cold manager fetch captures an Arc");
        let points=200;
        let samples=manager.generate_profile_samples(47.95,-122.95,47.95,-122.95,points,None,1);
        for sample in samples {
            assert_eq!(sample.source,ElevationSource::Us3dep);
            assert_eq!(sample.elevation_m.to_bits(),152.25f64.to_bits());
            assert_eq!(manager.get_elevation_cached_only(47.95,-122.95).to_bits(),152.25f64.to_bits());
            let worker=manager.get_elevation_sample_cached_worker(47.95,-122.95);
            assert_eq!(worker.source,ElevationSource::Us3dep);
            assert_eq!(worker.elevation_m.to_bits(),152.25f64.to_bits());
            assert_eq!(manager.inner.us3dep.get_elevation(47.95,-122.95,&owned,true).unwrap().to_bits(),150.0f64.to_bits());
            assert_eq!(manager.inner.us3dep.get_elevation_cached(47.95,-122.95,&owned).unwrap().to_bits(),150.0f64.to_bits());
        }
        let work=take_work();
        println!("actual warm dynamic sampling: {} manager and {} borrowed-provider reads, deep copies={}, buffer copies={}",points*3,points*2,work.clones,work.owned_buffers);
        assert_eq!(work,CopyWork::default());
    }).join().unwrap();
}

#[test]
fn link_cache_worker_preserves_large_and_small_manual_allowances() {
    let root = tempfile::tempdir().unwrap();
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            tile_cache_budget_mb: 8192,
            ..Default::default()
        },
    );
    let worker = manager.fork_for_link_cache();
    assert_eq!(worker.config().tile_cache_budget_mb, 8192);

    let small_manager = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        TerrainManagerConfig {
            tile_cache_budget_mb: 1024,
            ..Default::default()
        },
    );
    let small_worker = small_manager.fork_for_link_cache();
    assert_eq!(small_worker.config().tile_cache_budget_mb, 1024);
}

#[test]
fn automatic_link_worker_keeps_the_desktop_allowance() {
    let root = tempfile::tempdir().unwrap();
    let mut settings = serde_json::to_value(TerrainManagerConfig {
        tile_cache_budget_mb: 8192,
        ..Default::default()
    })
    .unwrap();
    settings["tile_cache_auto"] = serde_json::json!(true);
    let manager = TerrainManager::with_config_prepared(
        Some(root.path().to_path_buf()),
        serde_json::from_value(settings).unwrap(),
    );
    let worker = manager.fork_for_link_cache();
    assert_eq!(
        worker.config().tile_cache_budget_mb,
        8192,
        "automatic workers must not retain the fixed 2 GiB clamp"
    );
}

#[test]
fn cache_sizing_mode_survives_settings_round_trip() {
    let mut settings = serde_json::to_value(TerrainManagerConfig::default()).unwrap();
    settings["tile_cache_auto"] = serde_json::json!(false);
    settings["tile_cache_budget_mb"] = serde_json::json!(8192);
    let config: TerrainManagerConfig = serde_json::from_value(settings).unwrap();
    let saved = serde_json::to_value(config).unwrap();
    assert_eq!(saved["tile_cache_auto"], serde_json::json!(false));
    assert_eq!(saved["tile_cache_budget_mb"], serde_json::json!(8192));
}

#[test]
fn legacy_cache_defaults_migrate_without_overriding_custom_budgets() {
    for (budget, automatic) in [(1024, false), (2048, true), (4096, true), (8192, false)] {
        let mut settings = serde_json::to_value(TerrainManagerConfig::default()).unwrap();
        settings.as_object_mut().unwrap().remove("tile_cache_auto");
        settings["tile_cache_budget_mb"] = serde_json::json!(budget);
        let config: TerrainManagerConfig = serde_json::from_value(settings).unwrap();
        assert_eq!(config.automatic_tile_cache(), automatic);
        assert_eq!(config.tile_cache_budget_mb, budget);
    }
}

#[test]
fn changing_cache_mode_preserves_the_saved_manual_budget() {
    let mut config = TerrainManagerConfig {
        tile_cache_budget_mb: 8192,
        ..Default::default()
    };
    for automatic in [true, false, true] {
        config.tile_cache_auto = Some(automatic);
        config = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
        assert_eq!(config.automatic_tile_cache(), automatic);
        assert_eq!(config.tile_cache_budget_mb, 8192);
    }
    config.tile_cache_budget_mb = 4096;
    config.tile_cache_auto = Some(false);
    assert!(
        !config.automatic_tile_cache(),
        "an explicit choice overrides legacy-default migration"
    );
}

#[test]
fn placement_fix1_rejects_changed_dem_and_provider_during_or_after_slope_checks() {
    use crate::engine::site_finder::constraints::*;
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let (manager, mut raster) = fixture(root.path(), &[120.; 4]);
    let input = PlacementInput::capture(
        &PlacementSettings {
            max_slope_deg: Some(5.),
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    let rules = PlacementRules::compile(&input, &|| false).unwrap();
    let site = SiteFacts::new(47.9, -122.9, 6.);
    let checked = rules.receipt(&manager).unwrap();
    assert!(
        rules
            .evaluate(&rules.terrain_facts(site, &manager))
            .accepted()
    );
    assert!(checked.current(&manager));
    raster.tile = Arc::new(TerrainTile::from_dense(
        raster.source.bounds,
        2,
        2,
        vec![0., 4000., 0., 4000.],
    ));
    manager.local_source_store().replace(vec![raster]).unwrap();
    assert!(!checked.current(&manager));
    assert!(
        rules
            .evaluate(&rules.terrain_facts(site, &manager))
            .reason()
            .contains("Slope")
    );
    let changed = rules.receipt(&manager).unwrap();
    assert_ne!(checked, changed);
    let _reset = ResetHooks;
    UPDATE_HOOK.with_borrow_mut(|h| {
        *h = Some(Box::new(move |stage, manager| {
            if stage == UpdateStage::Odd {
                assert!(PlacementTerrain::capture(manager).is_err());
                assert!(!changed.current(manager));
            }
        }));
    });
    let data = manager.terrain_data_version();
    let mut provider = manager.config();
    provider.enable_glo30 = !provider.enable_glo30;
    manager.update_config(provider);
    assert_eq!(data, manager.terrain_data_version());
    assert!(!changed.current(&manager));
    let after = rules.receipt(&manager).unwrap();
    assert_eq!(after.digest, rules.digest());
    assert_ne!(after, changed);
}
