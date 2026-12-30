use super::{TerrainFixture, hilly_fixture};
use crate::map::srtm::{SrtmDrawMode, SrtmRenderOptions, SrtmTiles, TerrainRenderData};
use crate::map::water_vector::test_utils::{test_service, test_set_tile};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use walkers::{TileId, Tiles};
use crate::map::tiles::tile_key;

type Ring = Vec<(i32, i32)>;
type WaterFeature = Vec<Ring>;

/// Appends `value` as a protobuf base-128 varint.
fn integer(output: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        output.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

fn field(output: &mut Vec<u8>, number: u64, bytes: &[u8]) {
    integer(output, number << 3 | 2);
    integer(output, bytes.len() as u64);
    output.extend_from_slice(bytes);
}

/// Encodes a minimal Mapbox Vector Tile: one `water` layer (extent 4096, version 2) whose
/// polygon features are the given rings in tile coordinates, using delta/zigzag geometry commands.
fn mvt(features: &[WaterFeature]) -> Vec<u8> {
    let mut layer = Vec::new();
    field(&mut layer, 1, b"water");
    for rings in features {
        let mut geometry = Vec::new();
        let mut cursor = (0, 0);
        for ring in rings {
            integer(&mut geometry, 9);
            for (index, &(x, y)) in ring.iter().enumerate() {
                if index == 1 {
                    integer(&mut geometry, ((ring.len() - 1) as u64) << 3 | 2);
                }
                for delta in [x - cursor.0, y - cursor.1] {
                    integer(&mut geometry, ((delta as u32) << 1 ^ (delta >> 31) as u32) as u64);
                }
                cursor = (x, y);
            }
            integer(&mut geometry, 15);
        }
        let mut feature = vec![24, 3];
        field(&mut feature, 4, &geometry);
        field(&mut layer, 2, &feature);
    }
    integer(&mut layer, 5 << 3);
    integer(&mut layer, 4096);
    integer(&mut layer, 15 << 3);
    integer(&mut layer, 2);
    let mut tile = Vec::new();
    field(&mut tile, 3, &layer);
    tile
}

fn modes() -> [SrtmDrawMode; 6] {
    [
        SrtmDrawMode::GrayScaledSlope,
        SrtmDrawMode::ColoredSlopeAbsolute,
        SrtmDrawMode::ColoredSlopeRelative,
        SrtmDrawMode::XRay,
        SrtmDrawMode::XRayInverted,
        SrtmDrawMode::Rainbow,
    ]
}

fn options(draw_mode: SrtmDrawMode) -> SrtmRenderOptions {
    SrtmRenderOptions {
        draw_mode,
        opacity: 1.0,
        bottom_elevation_m: -100.0,
        top_elevation_m: 500.0,
        ..Default::default()
    }
}

fn render(
    fixture: &TerrainFixture,
    tile: TileId,
    options: SrtmRenderOptions,
    water: Option<crate::map::water_vector::WaterVectorService>,
) -> egui::ColorImage {
    SrtmTiles::render_tile(
        tile,
        options,
        TerrainRenderData {
            terrain: fixture.terrain.clone(),
            land_cover: fixture.land_cover.clone(),
            water: water.map(Arc::new),
        },
        Arc::new(AtomicUsize::new(0)),
        0,
    )
    .unwrap()
}

#[test]
fn authoritative_vector_land_overrides_raster_and_bundled_ocean() {
    let fixture = TerrainFixture::new(43.8, -78.7, (2, 2), &[75.0; 4], Some(11));
    let tile = fixture.tile_id(12);
    let water = test_service(12, &[(tile_key(tile), mvt(&[]))]);
    for mode in modes() {
        let fallback = render(&fixture, tile, options(mode), None);
        assert!(fallback.pixels.iter().all(|pixel| pixel.a() == 0));
        let vector_land = render(&fixture, tile, options(mode), Some(water.clone()));
        assert!(vector_land.pixels.iter().all(|pixel| pixel.a() == 255));
    }
}

#[test]
fn detailed_islands_and_fractional_shores_survive_every_style_and_opacity_path() {
    let fixture = TerrainFixture::new(43.8, -78.7, (2, 2), &[75.0; 4], Some(11));
    let tile = fixture.tile_id(12);
    let lake = vec![
        vec![(0, 0), (4096, 0), (4096, 4096), (0, 4096)],
        vec![(1001, 997), (1001, 3003), (2997, 3003), (2997, 997)],
    ];
    let water = test_service(12, &[(tile_key(tile), mvt(&[lake]))]);
    for mode in modes() {
        let content = render(&fixture, tile, options(mode), Some(water.clone()));
        assert_eq!(content.pixels[128 * 256 + 128].a(), 255, "island must remain land");
        assert_eq!(content.pixels[20 * 256 + 20].a(), 0, "water must reveal basemap");
        assert!(content.pixels.iter().any(|pixel| (1..255).contains(&pixel.a())));
        let zero = AtomicUsize::new(0);
        for opacity in [127, 255] {
            let (normal, multiply) = crate::map::opacity_tiles::recolor(
                &content, opacity, &zero, &zero, 0,
            ).unwrap();
            assert_eq!(normal.pixels[20 * 256 + 20], egui::Color32::TRANSPARENT);
            assert_eq!(&multiply[(20 * 256 + 20) * 4..(20 * 256 + 20) * 4 + 4], &[0; 4]);
            assert_eq!(normal.pixels[128 * 256 + 128].a(), opacity);
            assert_eq!(multiply[(128 * 256 + 128) * 4 + 3], opacity);
        }
    }
}

#[test]
fn water_arrival_keeps_fallback_and_refreshes_only_the_affected_terrain_tile() {
    let fixture = TerrainFixture::new(36.24, -116.5, (2, 2), &[75.0; 4], Some(31));
    let first = fixture.tile_id(12);
    let second = TileId { x: first.x + 1, ..first };
    let water = test_service(12, &[]);
    let mut tiles = SrtmTiles::new(fixture.terrain.clone(), egui::Context::default())
        .with_land_cover(fixture.land_cover.clone().unwrap())
        .with_water(Arc::new(water.clone()));
    tiles.set_options(options(SrtmDrawMode::GrayScaledSlope));
    let visible = std::collections::HashSet::from([first, second]);
    tiles.set_visible_tiles(visible.clone());
    crate::map::opacity_test_support::wait_tile(&mut tiles, first);
    crate::map::opacity_test_support::wait_tile(&mut tiles, second);
    let original = tiles.tiles.test_pixels(first).unwrap();
    let other = tiles.tiles.test_pixels(second).unwrap();
    assert!(original.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
    test_set_tile(&water, tile_key(first), &mvt(&[vec![vec![(0, 0), (4096, 0), (4096, 4096), (0, 4096)]]]));
    tiles.set_visible_tiles(visible);
    assert!(tiles.at(first).is_some(), "last fallback remains visible during refresh");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        tiles.at(first);
        if tiles.tiles.test_pixels(first).unwrap().as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "water refresh did not finish");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(Arc::ptr_eq(&other, &tiles.tiles.test_pixels(second).unwrap()), "unaffected terrain must retain its content");
}

#[test]
fn pan_back_reuses_terrain_when_vector_water_is_unchanged() {
    use crate::map::opacity_test_support::{count, wait_tile};
    let fixture = TerrainFixture::new(33.31, -112.7, (2, 2), &[75.0; 4], Some(31));
    let first = fixture.tile_id(12);
    let second = TileId {
        x: first.x + 1,
        ..first
    };
    let water = test_service(12, &[(tile_key(first), mvt(&[])), (tile_key(second), mvt(&[]))]);
    let mut tiles = SrtmTiles::new(fixture.terrain.clone(), egui::Context::default())
        .with_water(Arc::new(water.clone()));
    count("srtm", first);
    tiles.set_visible_tiles(std::collections::HashSet::from([first]));
    wait_tile(&mut tiles, first);
    let sampled = count("srtm", first);
    let original = tiles.tiles.test_pixels(first).unwrap();
    tiles.set_visible_tiles(std::collections::HashSet::from([second]));
    wait_tile(&mut tiles, second);
    tiles.set_visible_tiles(std::collections::HashSet::from([first]));
    wait_tile(&mut tiles, first);
    assert_eq!(
        count("srtm", first),
        sampled,
        "unchanged water resampled terrain"
    );
    assert_eq!(tiles.tiles.test_pixels(first).unwrap(), original);

    // A water change while offscreen must still invalidate the retained colors.
    tiles.set_visible_tiles(std::collections::HashSet::from([second]));
    test_set_tile(
        &water,
        tile_key(first),
        &mvt(&[vec![vec![(0, 0), (4096, 0), (4096, 4096), (0, 4096)]]]),
    );
    tiles.set_visible_tiles(std::collections::HashSet::from([first]));
    // Stale textures were discarded when panning away, so wait for the new image.
    wait_tile(&mut tiles, first);
    assert!(count("srtm", first) > sampled);
    assert!(
        tiles
            .tiles
            .test_pixels(first)
            .unwrap()
            .as_chunks::<4>().0.iter()
            .all(|p| p[3] == 0)
    );
}


fn circle(x: f64, y: f64, radius: f64, hole: bool) -> Ring {
    let mut ring: Ring = (0..24).map(|index| {
        let angle = index as f64 * std::f64::consts::TAU / 24.0;
        ((x + radius * angle.cos()).round() as i32, (y + radius * angle.sin()).round() as i32)
    }).collect();
    if hole { ring.reverse(); }
    ring
}

fn scenes() -> [(&'static str, Vec<WaterFeature>); 3] {
    let coastline = vec![vec![vec![(0, 0), (1580, 0), (1500, 512), (2050, 1024), (1750, 1536), (2400, 2048), (1900, 2560), (2560, 3072), (2200, 4096), (0, 4096)]]];
    let lake = vec![vec![circle(2048.0, 2048.0, 1600.0, false), circle(1800.0, 1900.0, 370.0, true), circle(2400.0, 2600.0, 230.0, true)]];
    let centre = [2000, 1450, 1900, 2600, 2300, 2800, 2450, 2050, 2300];
    let mut river: Ring = centre.iter().enumerate().map(|(index, x)| (*x + 120, index as i32 * 512)).collect();
    river.extend(centre.iter().enumerate().rev().map(|(index, x)| (*x - 120, index as i32 * 512)));
    [("irregular-coastline", coastline), ("lake-with-islands", lake), ("river", vec![vec![river]])]
}

fn composite(content: &egui::ColorImage, multiply: bool) -> image::RgbaImage {
    let zero = AtomicUsize::new(0);
    let (normal, straight) = crate::map::opacity_tiles::recolor(content, 204, &zero, &zero, 0).unwrap();
    let background = [226.0, 232.0, 235.0];
    image::RgbaImage::from_fn(256, 256, |x, y| {
        let index = (y * 256 + x) as usize;
        let a = normal.pixels[index].a() as f32 / 255.0;
        let mut rgba = [0; 4];
        for channel in 0..3 {
            rgba[channel] = if multiply {
                background[channel] * (1.0 - a + straight[index * 4 + channel] as f32 / 255.0 * a)
            } else {
                normal.pixels[index].to_array()[channel] as f32 + background[channel] * (1.0 - a)
            }.round().clamp(0.0, 255.0) as u8;
        }
        rgba[3] = 255;
        image::Rgba(rgba)
    })
}

#[test]
#[ignore = "explicit fixture image capture writes PNG comparisons; run with RIDGECAST_WATER_CAPTURE_DIR"]
fn capture_vector_water_terrain_comparisons() {
    let destination = std::path::PathBuf::from(std::env::var_os("RIDGECAST_WATER_CAPTURE_DIR").expect("capture destination"));
    std::fs::create_dir_all(&destination).unwrap();
    let fixture = hilly_fixture(36.24, -116.5);
    for (name, features) in scenes() {
        for zoom in [10, 12, 14] {
            let tile = fixture.tile_id(zoom);
            let water = test_service(zoom, &[(tile_key(tile), mvt(&features))]);
            let mut sheet = image::RgbaImage::new(1024, 1536);
            for (row, mode) in modes().into_iter().enumerate() {
                let settings = options(mode);
                assert!(!settings.contour_10m && !settings.contour_100m && !settings.contour_500m && settings.contour_custom.is_none());
                let before = render(&fixture, tile, settings.clone(), None);
                let after = render(&fixture, tile, settings, Some(water.clone()));
                assert!(after.pixels.iter().any(|pixel| pixel.a() == 0));
                assert!(after.pixels.iter().any(|pixel| pixel.a() == 255));
                assert!(after.pixels.iter().any(|pixel| (1..255).contains(&pixel.a())));
                for (column, image) in [composite(&before, false), composite(&after, false), composite(&before, true), composite(&after, true)].into_iter().enumerate() {
                    image::imageops::replace(&mut sheet, &image, column as i64 * 256, row as i64 * 256);
                }
            }
            let path = destination.join(format!("{name}-z{zoom}.png"));
            sheet.save(&path).unwrap();
            println!("CAPTURED {}", path.display());
        }
    }
    std::fs::write(destination.join("README.txt"), "Synthetic water/terrain fixtures through production decoder, rasterizer, terrain renderer and opacity paths. These are worker-output comparisons, not desktop/GPU screenshots or surveyed geographic views. Columns: Normal before, Normal after, Multiply before, Multiply after. Rows: Gray slope, Absolute colored slope, Relative colored slope, XRay, Inverted XRay, Rainbow. Zooms 10,12,14; contours unchecked; neutral None-basemap background. Water provider attribution is validated separately in the application source. Shapes are repeated in tile space at each zoom to compare raster/display scale.").unwrap();
}
