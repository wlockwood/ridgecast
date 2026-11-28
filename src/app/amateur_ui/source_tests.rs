use super::*;
use crate::app::amateur_render::ScoreContext;
use crate::engine::landcover::LandCoverManager;
use crate::engine::local_raster::{LocalRaster, RasterRole};
use crate::engine::terrain::{TerrainManager, TerrainManagerConfig};

fn raster(root: &std::path::Path, name: &str, role: RasterRole, value: f32) -> LocalRaster {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let path = root.join(name);
    {
        let mut file = std::fs::File::create(&path).unwrap();
        let mut encoder = TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, 20.0, 2.0, 0.0][..])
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
        image.write_data(&[value; 4]).unwrap();
    }
    crate::engine::local_raster::import(&path, root, role, "metres", "fixture", &Default::default())
        .unwrap()
}

fn terrain(root: &std::path::Path, raster: &LocalRaster) -> Arc<TerrainManager> {
    Arc::new(TerrainManager::with_config_prepared(
        Some(root.into()),
        TerrainManagerConfig {
            local_dem_sources: vec![raster.source.clone()],
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            downloads_offline: true,
            ..Default::default()
        },
    ))
}

fn source_context(
    terrain: &Arc<TerrainManager>,
    cover: Option<&Arc<LandCoverManager>>,
) -> ScoreContext {
    ScoreContext::new(
        [1, 2, 3, 4, 5, 6, 7, u64::from(cover.is_some())],
        None,
        terrain,
        cover.map(|cover| (cover, 0)),
        crate::engine::site_finder::SiteSampleMode::HexCenter,
    )
}

#[test]
fn actual_same_manager_same_count_terrain_replacement_invalidates_idle_scores() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let mut raster = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &raster);
    terrain.local_source_store().insert(raster.clone()).unwrap();
    assert_eq!(terrain.get_elevation_cached_only(1.95, 20.05), 120.0);
    let config_revision = terrain.configuration_revision();
    let data_before = terrain.terrain_data_version();
    let ctx = egui::Context::default();
    let mut state = state();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(source_context(&terrain, None), Some(view.clone()));
    state.site_score_cache.insert((1, 2), Default::default());
    state.site_score_failed.insert((3, 4));
    let generation = state.site_score_revision;
    replace_pixels(&mut raster, 240.0);
    terrain.local_source_store().insert(raster).unwrap();
    assert_eq!(terrain.get_elevation_cached_only(1.95, 20.05), 240.0);
    assert_eq!(terrain.config().local_dem_sources.len(), 1);
    assert_eq!(terrain.configuration_revision(), config_revision);
    assert!(terrain.terrain_data_version() > data_before);
    state.prepare_site_score_request(source_context(&terrain, None), Some(view));
    assert!(
        state.site_score_cache.is_empty(),
        "actual replaced terrain must invalidate idle cached RF scores"
    );
    assert!(state.site_score_failed.is_empty());
    assert_ne!(state.site_score_revision, generation);
}

#[test]
fn actual_same_manager_same_count_cover_replacement_invalidates_only_consuming_scores() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let dem = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &dem);
    let first = raster(
        root.path(),
        "water.tif",
        RasterRole::EsaWorldCover2021,
        80.0,
    );
    let second = raster(
        root.path(),
        "forest.tif",
        RasterRole::EsaWorldCover2021,
        10.0,
    );
    let cover = Arc::new(LandCoverManager::new(Some(root.path().join("cover"))));
    cover
        .configure_worldcover(&[first.source], &Default::default())
        .unwrap();
    assert_eq!(
        cover
            .categorical_sample(1.95, 20.05)
            .unwrap()
            .original_class,
        80
    );
    let old = source_context(&terrain, Some(&cover));
    let disabled = source_context(&terrain, None);
    let data_before = cover.data_revision();
    cover
        .configure_worldcover(&[second.source], &Default::default())
        .unwrap();
    assert_eq!(
        cover
            .categorical_sample(1.95, 20.05)
            .unwrap()
            .original_class,
        10
    );
    assert!(cover.data_revision() > data_before);
    assert!(disabled == source_context(&terrain, None));
    assert!(
        old != source_context(&terrain, Some(&cover)),
        "one WorldCover raster replaced by one different raster must change the consuming RF context"
    );
}

/// Swaps in a same-sized tile of constant `value`, so the raster keeps its footprint and cell count
/// but its contents differ (the "same count, different data" case these tests exercise).
fn replace_pixels(raster: &mut LocalRaster, value: f32) {
    raster.tile = Arc::new(crate::engine::terrain::TerrainTile {
        bounds: raster.tile.bounds,
        width: raster.tile.width,
        height: raster.tile.height,
        storage: crate::engine::terrain::TerrainStorage::Dense(vec![
            value;
            raster
                .tile
                .dense_pixels()
                .unwrap_or_default()
                .len()
        ]),
    });
}

/// Plays back what a scoring worker would send for `batch` (data acknowledgement, one score per
/// location unless `failed`, then the batch-finished event) without running a real solve.
fn complete_batch(
    state: &AmateurUiState,
    revision: u64,
    batch: &[(f64, f64)],
    data: crate::app::amateur_render::ScoreDataRevision,
    failed: bool,
) {
    state
        .event_tx
        .send(HamEvent::SiteScoreData { revision, data })
        .unwrap();
    if !failed {
        for &(lat, lon) in batch {
            state
                .event_tx
                .send(HamEvent::SiteScore {
                    revision,
                    location: (lat.to_bits(), lon.to_bits()),
                    score: Default::default(),
                })
                .unwrap();
        }
    }
    state
        .event_tx
        .send(HamEvent::SiteScoreBatchFinished {
            revision,
            locations: batch
                .iter()
                .map(|&(lat, lon)| (lat.to_bits(), lon.to_bits()))
                .collect(),
            failed,
        })
        .unwrap();
}

#[test]
fn two_live_batches_acknowledge_reversed_load_revisions_without_restart_or_exhausted_scans() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let mut raster = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &raster);
    let cover = Arc::new(LandCoverManager::new(Some(root.path().join("cover"))));
    let ctx = egui::Context::default();
    let mut state = state();
    state.markers = Default::default();
    state.markers.publish(Arc::new(
        (0..32)
            .map(|index| {
                let mut marker = marker();
                marker.lat = index as f64;
                marker
            })
            .collect(),
    ));
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
    let (revision, first) = state.begin_site_score_batch().unwrap();
    let (_, second) = state.begin_site_score_batch().unwrap();
    terrain.local_source_store().insert(raster.clone()).unwrap();
    cover
        .configure_worldcover(&[], &Default::default())
        .unwrap();
    let earlier = source_context(&terrain, Some(&cover)).data;
    replace_pixels(&mut raster, 240.0);
    terrain.local_source_store().insert(raster.clone()).unwrap();
    cover
        .configure_worldcover(&[], &Default::default())
        .unwrap();
    let later = source_context(&terrain, Some(&cover)).data;
    assert!(later.terrain > earlier.terrain);
    assert!(later.land_cover > earlier.land_cover);
    for _ in 0..1000 {
        state
            .prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
        assert_eq!(state.site_score_revision, revision);
        assert!(state.begin_site_score_batch().is_none());
    }
    complete_batch(&state, revision, &second, later, false);
    state.poll(&ctx);
    assert_eq!(state.site_score_workers_in_flight, 1);
    complete_batch(&state, revision, &first, earlier, false);
    state.poll(&ctx);
    assert_eq!(state.site_score_context_key.as_ref().unwrap().data, later);
    assert_eq!(state.site_score_workers_in_flight, 0);
    assert_eq!(state.site_score_cache.len(), 32);
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
    assert!(state.begin_site_score_batch().is_none());
    SCORE_VISITS.set(0);
    for _ in 0..1000 {
        state
            .prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
        assert!(state.begin_site_score_batch().is_none());
    }
    assert_eq!(SCORE_VISITS.get(), 0);
    assert_eq!(state.site_score_revision, revision);
    eprintln!(
        "PA10 data arrivals: 2 admitted batches, 1000 active frames without cancellation, 1000 exhausted frames with 0 desired scans"
    );
    // An idle arrival after the acknowledged solve interval must refresh again.
    replace_pixels(&mut raster, 360.0);
    terrain.local_source_store().insert(raster).unwrap();
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view));
    assert!(state.site_score_cache.is_empty());
    assert_ne!(state.site_score_revision, revision);
    assert_eq!(state.begin_site_score_batch().unwrap().1, first);
}

#[test]
fn failed_live_batch_acknowledges_loads_but_later_idle_arrival_retries() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let raster = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &raster);
    let ctx = egui::Context::default();
    let mut state = state();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(source_context(&terrain, None), Some(view.clone()));
    let (revision, batch) = state.begin_site_score_batch().unwrap();
    terrain.local_source_store().insert(raster.clone()).unwrap();
    complete_batch(
        &state,
        revision,
        &batch,
        source_context(&terrain, None).data,
        true,
    );
    state.poll(&ctx);
    for _ in 0..1000 {
        state.prepare_site_score_request(source_context(&terrain, None), Some(view.clone()));
        assert_eq!(state.site_score_revision, revision);
        assert!(state.begin_site_score_batch().is_none());
    }
    assert_eq!(state.site_score_failed.len(), 1);
    terrain.local_source_store().insert(raster).unwrap();
    state.prepare_site_score_request(source_context(&terrain, None), Some(view));
    assert!(state.site_score_failed.is_empty());
    assert_eq!(state.begin_site_score_batch().unwrap().1, batch);
}

#[test]
fn immediate_settings_and_manager_changes_reject_old_data_acknowledgements() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let raster = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &raster);
    let cover = Arc::new(LandCoverManager::new(Some(root.path().join("cover"))));
    let replacement = Arc::new(LandCoverManager::new(Some(root.path().join("other"))));
    assert_eq!(cover.data_revision(), replacement.data_revision());
    let ctx = egui::Context::default();
    let mut state = state();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
    let (old, batch) = state.begin_site_score_batch().unwrap();
    state.prepare_site_score_request(
        source_context(&terrain, Some(&replacement)),
        Some(view.clone()),
    );
    assert_ne!(state.site_score_revision, old);
    let current = state.site_score_context_key.as_ref().unwrap().data;
    terrain.local_source_store().insert(raster).unwrap();
    complete_batch(
        &state,
        old,
        &batch,
        source_context(&terrain, Some(&cover)).data,
        false,
    );
    state.poll(&ctx);
    assert_eq!(state.site_score_context_key.as_ref().unwrap().data, current);
    assert!(state.site_score_cache.is_empty());
    for change in 0..3 {
        let mut key = source_context(&terrain, Some(&replacement));
        state.prepare_site_score_request(key.clone(), Some(view.clone()));
        let (before, _) = state.begin_site_score_batch().unwrap();
        match change {
            0 => key.bits[6] += 1, // document replacement
            1 => key.terrain_revision += 2,
            _ => key.land_cover_revision = Some(1),
        }
        state.prepare_site_score_request(key, Some(view.clone()));
        assert_ne!(state.site_score_revision, before);
        complete_batch(&state, before, &batch, current, true);
        state.poll(&ctx);
    }
}

#[test]
fn canopy_sampling_tracks_cover_even_without_clutter_and_clutter_toggle_changes_context() {
    use crate::engine::site_finder::SiteSampleMode;
    for sample in SiteSampleMode::ALL {
        for clutter in [false, true] {
            assert_eq!(
                crate::app::amateur_render::score_reads_land_cover(clutter, sample),
                clutter || sample == SiteSampleMode::HexHighestLandCover
            );
        }
    }
    let mut before = context();
    before.sample = SiteSampleMode::HexHighestLandCover;
    before.land_cover_revision = Some(1);
    let mut after = before.clone();
    after.bits[7] = 1;
    assert!(before != after);
}

#[test]
fn external_cover_replacement_after_worker_acknowledgement_invalidates_on_publication() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let root = tempfile::tempdir().unwrap();
    let dem = raster(root.path(), "dem.tif", RasterRole::BareEarthDem, 120.0);
    let terrain = terrain(root.path(), &dem);
    let water = raster(
        root.path(),
        "water.tif",
        RasterRole::EsaWorldCover2021,
        80.0,
    );
    let forest = raster(
        root.path(),
        "forest.tif",
        RasterRole::EsaWorldCover2021,
        10.0,
    );
    let cover = Arc::new(LandCoverManager::new(Some(root.path().join("cover"))));
    cover
        .configure_worldcover(&[water.source], &Default::default())
        .unwrap();
    let ctx = egui::Context::default();
    let mut state = state();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view.clone()));
    let (old, batch) = state.begin_site_score_batch().unwrap();
    complete_batch(
        &state,
        old,
        &batch,
        source_context(&terrain, Some(&cover)).data,
        false,
    );
    // This is outside the acknowledged live interval even though the UI has
    // not yet polled the completion. Never overwrite this newer revision.
    cover
        .configure_worldcover(&[forest.source], &Default::default())
        .unwrap();
    assert_eq!(
        cover
            .categorical_sample(1.95, 20.05)
            .unwrap()
            .original_class,
        10
    );
    state.poll(&ctx);
    assert_eq!(state.site_score_cache.len(), 1);
    state.prepare_site_score_request(source_context(&terrain, Some(&cover)), Some(view));
    assert!(state.site_score_cache.is_empty());
    assert_ne!(state.site_score_revision, old);
    assert_eq!(state.begin_site_score_batch().unwrap().1, batch);
}
