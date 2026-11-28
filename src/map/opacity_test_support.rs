use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use walkers::{TileId, Tiles};
// Per-(renderer kind, tile) sample counters. Renderers call `sampled` under `cfg(test)`;
// a tile is counted only after `count` has registered it, so unrelated tests do not add noise.
type Counts = HashMap<(&'static str, TileId), usize>;
static COUNTS: LazyLock<Mutex<Counts>> = LazyLock::new(|| Mutex::new(HashMap::new()));
pub(super) fn sampled(kind: &'static str, id: TileId, samples: usize) {
    if let Some(count) = COUNTS.lock().unwrap().get_mut(&(kind, id)) {
        *count += samples;
    }
}
pub(super) fn count(kind: &'static str, id: TileId) -> usize {
    *COUNTS.lock().unwrap().entry((kind, id)).or_default()
}
pub(super) fn wait_tile(tiles: &mut impl Tiles, id: TileId) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while tiles.at(id).is_none() {
        assert!(Instant::now() < deadline, "tile worker timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(super) fn id(lat: f64, lon: f64, zoom: u8) -> TileId {
    let n = 2.0_f64.powi(zoom as i32);
    TileId {
        x: ((lon + 180.) / 360. * n).floor() as u32,
        y: ((1. - lat.to_radians().tan().asinh() / std::f64::consts::PI) / 2. * n).floor() as u32,
        zoom,
    }
}
/// Alpha values every opacity renderer must agree with the legacy oracle on.
///
/// Each value costs one full oracle tile render per draw mode, so the default
/// set is the byte boundaries where the quantizer can truncate or round the
/// wrong way, plus the float edge cases below. The linear interior bytes
/// between those boundaries all take the same path and added ~60 s to the
/// suite on `pa08_srtm_all_modes_alpha_contours_water_match_frozen_renderer`
/// alone. Set `RIDGECAST_EXHAUSTIVE_OPACITY=1` to sweep all 256 bytes.
pub(super) fn opacities() -> Vec<f32> {
    let bytes: Vec<u16> = if std::env::var_os("RIDGECAST_EXHAUSTIVE_OPACITY").is_some() {
        (0..=255).collect()
    } else {
        vec![0, 1, 2, 3, 126, 127, 128, 129, 252, 253, 254, 255]
    };
    let mut a: Vec<_> = bytes.into_iter().map(|v| v as f32 / 255.).collect();
    a.extend([
        f32::from_bits(1),
        0.49 / 255.,
        0.5 / 255.,
        0.51 / 255.,
        -0.0,
        -1.,
        2.,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ]);
    a
}
/// Asserts that recolouring `content` at `opacity` reproduces the frozen oracle image, and
/// that the multiply-blend bytes match too. `round` selects the oracle's alpha quantiser:
/// rounded (DSM, land cover) or truncated (SRTM).
pub(super) fn compare(
    content: &egui::ColorImage,
    opacity: f32,
    round: bool,
    expected: egui::ColorImage,
) {
    let alpha = if round {
        (opacity.clamp(0., 1.) * 255.).round() as u8
    } else {
        (opacity * 255.) as u8
    };
    let zero = std::sync::atomic::AtomicUsize::new(0);
    let (image, bytes) = super::opacity_tiles::recolor(content, alpha, &zero, &zero, 0).unwrap();
    assert_eq!(image.size, expected.size);
    assert_eq!(image.source_size, expected.source_size);
    assert_eq!(
        image.pixels,
        expected.pixels,
        "opacity bits {}",
        opacity.to_bits()
    );
    assert_eq!(
        bytes,
        super::blend::unmultiplied_rgba(&expected),
        "multiply opacity bits {}",
        opacity.to_bits()
    );
}
pub(super) fn raster(
    key: &str,
    role: crate::engine::local_raster::RasterRole,
    bounds: crate::engine::terrain::RasterBounds,
    data: Vec<f32>,
) -> crate::engine::local_raster::LocalRaster {
    use crate::engine::{
        local_raster::{LocalRaster, LocalRasterSource},
        terrain::TerrainTile,
    };
    LocalRaster {
        source: LocalRasterSource {
            sha256: key.into(),
            name: key.into(),
            original_path: Default::default(),
            cached_path: Default::default(),
            role,
            bounds,
            width: 4,
            height: 4,
            vertical_units: "m".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.,
            enabled: true,
        },
        tile: Arc::new(TerrainTile {
            bounds,
            width: 4,
            height: 4,
            storage: crate::engine::terrain::TerrainStorage::Dense(data),
        }),
    }
}
use std::sync::Arc;

pub(super) fn land_cover(
    dir: &std::path::Path,
    lat: i32,
    lon: i32,
    seed: usize,
) -> Arc<crate::engine::landcover::LandCoverManager> {
    use tiff::encoder::{TiffEncoder, colortype::Gray8};
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!(
        "nlcd_{}{:02}_{}{:03}.tif",
        if lat >= 0 { 'n' } else { 's' },
        lat.abs(),
        if lon >= 0 { 'e' } else { 'w' },
        lon.abs()
    ));
    let classes = [
        0u8, 11, 12, 21, 22, 23, 24, 31, 41, 42, 43, 52, 71, 81, 82, 90, 95,
    ];
    let pixels: Vec<_> = (0..64 * 64)
        .map(|i| classes[(i + seed) % classes.len()])
        .collect();
    TiffEncoder::new(std::fs::File::create(path).unwrap())
        .unwrap()
        .new_image::<Gray8>(64, 64)
        .unwrap()
        .write_data(&pixels)
        .unwrap();
    let manager = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
        dir.to_path_buf(),
    )));
    manager.load_cached_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5);
    assert!(
        manager
            .loaded_tile_for_point(lat as f64 + 0.5, lon as f64 + 0.5)
            .is_some()
    );
    manager
}
