use std::path::Path;

#[test]
fn population_routing_resumes_only_within_verified_equivalent_delivery_paths() {
    let root = tempfile::tempdir().unwrap();
    let partial = root.path().join("che.tif.tmp");
    let defaults = super::default_population_sources();
    let known_url = super::population_source_tiff_url(&defaults[1], "CHE", "che");
    std::fs::write(&partial, b"partial").unwrap();
    super::write_partial_source(&partial, &known_url, Some(99));

    let deliveries = super::population_deliveries(&defaults, ("CHE", "che"), &partial);
    assert_eq!(deliveries[0].url, known_url);

    let mut with_custom = defaults;
    with_custom.insert(
        1,
        super::PopulationSource::new(
            "Custom",
            "https://mirror.example/files",
            super::PopulationSourceLayout::FlatTiff,
            false,
        ),
    );
    let deliveries = super::population_deliveries(&with_custom, ("CHE", "che"), &partial);
    assert!(deliveries[1].url.starts_with("https://mirror.example/"));
    assert_eq!(deliveries[2].url, known_url);
}
use super::*;

#[test]
fn scan_fork_freezes_sources_and_coordinates_shared_downloads() {
    let directory = tempfile::tempdir().unwrap();
    let manager = PopulationManager::new(Some(directory.path().into()));
    let sources = manager.sources();
    let frozen = manager.fork_for_site_scan();
    manager.update_sources(Vec::new());
    assert_eq!(frozen.sources(), sources);
    manager
        .in_flight_downloads
        .lock()
        .unwrap()
        .insert("USA".into());
    assert!(frozen.is_loading_data());
    frozen
        .in_flight_downloads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    assert!(!manager.is_loading_data());
}

#[test]
fn population_samples_from_right_edge_tile_use_its_decoded_width() {
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;

    let path = std::env::temp_dir().join(format!(
        "ridgecast-population-edge-{}-{:?}.tif",
        std::process::id(),
        std::thread::current().id()
    ));
    let file = std::fs::File::create(&path).expect("create test raster");
    let mut encoder = TiffEncoder::new(file).expect("create TIFF encoder");
    let mut image = encoder.image_directory().expect("create TIFF directory");
    let first_tile = vec![0.0f32; 16 * 16];
    let mut edge_tile = vec![0.0f32; 16 * 16];
    for row in 0..16 {
        edge_tile[row * 16] = (row + 1) as f32 * 10.0;
    }
    let first_offset = image.write_data(first_tile.as_slice()).expect("first tile");
    let edge_offset = image.write_data(edge_tile.as_slice()).expect("edge tile");
    image.write_tag(Tag::ImageWidth, 17u32).unwrap();
    image.write_tag(Tag::ImageLength, 16u32).unwrap();
    image.write_tag(Tag::BitsPerSample, 32u16).unwrap();
    image.write_tag(Tag::Compression, 1u16).unwrap();
    image
        .write_tag(Tag::PhotometricInterpretation, 1u16)
        .unwrap();
    image.write_tag(Tag::SamplesPerPixel, 1u16).unwrap();
    image.write_tag(Tag::SampleFormat, 3u16).unwrap();
    image.write_tag(Tag::TileWidth, 16u32).unwrap();
    image.write_tag(Tag::TileLength, 16u32).unwrap();
    image
        .write_tag(
            Tag::TileOffsets,
            &[first_offset as u32, edge_offset as u32][..],
        )
        .unwrap();
    image
        .write_tag(Tag::TileByteCounts, &[1024u32, 1024][..])
        .unwrap();
    image
        .write_tag(Tag::ModelPixelScaleTag, &[1.0f64, 1.0, 0.0][..])
        .unwrap();
    image
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0f64, 0.0, 0.0, 0.0, 16.0, 0.0][..],
        )
        .unwrap();
    image.finish().expect("finish TIFF");
    drop(encoder);

    let tile = Arc::new(
        PopulationManager::load_tile_from_disk(&path, "TST", "test").expect("load test raster"),
    );
    let score = tile.sum_centers(&[(14.5, 16.5)]);
    let density = tile.population_density_in_circle(14.5, 16.5, 1.0);
    let centers = [(14.5, 0.5), (14.5, 16.5), (32.0, 40.0)];
    let sampled =
        PopulationManager::coverage_hex_populations(&[tile.clone(), tile.clone()], &centers, 50.0);
    assert_eq!(sampled[0], Some(0.0), "a usable zero-population pixel");
    let expected = tile.sum_centers_scaled(&centers[1..2], Some(50.0));
    assert!(
        (sampled[1].unwrap() - expected).abs() < 1e-12,
        "overlap counts once"
    );
    assert_eq!(sampled[2], None, "an unrelated raster supplies no sample");
    drop(tile);
    std::fs::remove_file(&path).expect("remove test raster");
    assert_eq!(score, 20.0, "second row of the right edge tile");
    assert!(density.is_some_and(|value| value > 0.0));
}

#[test]
fn download_url_format() {
    let sources = default_population_sources();
    let url = population_source_tiff_url(&sources[1], "USA", "usa");
    assert_eq!(
        url,
        "https://data.source.coop/wfp/wp-pop-icunadj/usa/usa_ppp_2020_UNadj_constrained.tif"
    );

    let github = PopulationSource::new(
        "Custom GitHub mirror",
        "https://github.com/example/worldpop-mirror/releases/download/v2020",
        PopulationSourceLayout::GitHubRelease,
        true,
    );
    let gh_url = population_source_tiff_url(&github, "USA", "usa");
    assert_eq!(
        gh_url,
        "https://github.com/example/worldpop-mirror/releases/download/v2020/usa_ppp_2020_UNadj_constrained.tif"
    );

    assert_eq!(
        build_flat_worldpop_url(&sources[0].base_url, "aus"),
        "https://worldpop.ridgecast.org/aus_ppp_2020_UNadj_constrained.tif"
    );
    assert_eq!(
        build_github_archive_part_url(&github.base_url, "aus", 1),
        "https://github.com/example/worldpop-mirror/releases/download/v2020/aus_ppp_2020_UNadj_constrained.7z.001"
    );
    assert_eq!(
        build_github_archive_part_url(&github.base_url, "usa", 2),
        "https://github.com/example/worldpop-mirror/releases/download/v2020/usa_ppp_2020_UNadj_constrained.7z.002"
    );
}

fn write_population_fixture(path: &Path, people: f32) {
    write_population_at(path, people, 0., 1.);
}
fn write_population_at(path: &Path, people: f32, west: f64, north: f64) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;

    let file = std::fs::File::create(path).unwrap();
    let mut encoder = TiffEncoder::new(file).unwrap();
    let mut image = encoder.new_image::<Gray32Float>(1, 1).unwrap();
    image
        .encoder()
        .write_tag(Tag::ModelPixelScaleTag, &[1.0f64, 1.0, 0.0][..])
        .unwrap();
    image
        .encoder()
        .write_tag(
            Tag::ModelTiepointTag,
            &[0.0f64, 0.0, 0.0, west, north, 0.0][..],
        )
        .unwrap();
    image.write_data(&[people]).unwrap();
}

#[test]
fn constrained_cache_is_loaded_without_downloading() {
    let scratch = archive_scratch("constrained-cache");
    write_population_fixture(&scratch.join("usa_ppp_2020_UNadj_constrained.tif"), 42.0);
    let manager = PopulationManager::with_sources(Some(scratch.clone()), vec![]);
    let tile = manager
        .fetch_tile_for_country("USA")
        .expect("load constrained cache");
    assert_eq!(tile.id, "worldpop_usa_2020_UNadj_constrained");
    assert_eq!(tile.sum_centers(&[(0.5, 0.5)]), 42.0);
    drop(tile);
    drop(manager);
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn preload_uses_constrained_cache_instead_of_legacy_raster() {
    let scratch = archive_scratch("preload-constrained");
    write_population_fixture(&scratch.join("usa_ppp_2020.tif"), 1.0);
    write_population_fixture(&scratch.join("usa_ppp_2020_UNadj_constrained.tif"), 42.0);
    let manager = Arc::new(PopulationManager::with_sources(
        Some(scratch.clone()),
        vec![],
    ));
    manager.preload_cached_tiles();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !manager.has_loaded_data() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let tiles = manager.tiles.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0].sum_centers(&[(0.5, 0.5)]), 42.0);
    drop(tiles);
    drop(manager);
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn legacy_archive_raster_cannot_be_cached_as_constrained() {
    let scratch = archive_scratch("legacy-raster");
    write_population_fixture(&scratch.join("usa_ppp_2020.tif"), 1.0);
    assert_eq!(
        locate_extracted_tiff(
            &scratch,
            std::ffi::OsStr::new("usa_ppp_2020_UNadj_constrained.tif")
        ),
        None
    );
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn an_overlapping_nodata_country_does_not_hide_population_density() {
    let scratch = archive_scratch("overlapping-countries");
    write_population_fixture(
        &scratch.join("usa_ppp_2020_UNadj_constrained.tif"),
        -99999.0,
    );
    write_population_fixture(&scratch.join("aut_ppp_2020_UNadj_constrained.tif"), 42.0);
    let manager = PopulationManager::with_sources(Some(scratch.clone()), vec![]);
    let usa = manager.fetch_tile_for_country("USA").unwrap();
    let austria = manager.fetch_tile_for_country("AUT").unwrap();
    let expected = austria.population_density_in_circle(0.5, 0.5, 1.0);
    assert!(expected.is_some_and(|density| density > 0.0));
    assert_eq!(
        manager.population_density_in_circle(0.5, 0.5, 1.0),
        expected
    );
    drop(usa);
    drop(austria);
    drop(manager);
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn saved_legacy_upstream_is_migrated_without_enabling_it() {
    let sources: Vec<PopulationSource> = serde_json::from_str(r#"[
            {"enabled": false, "label": "My upstream", "base_url": "https://data.worldpop.org/GIS/Population/Global_2000_2020/2020/", "layout": "world_pop_directory", "multipart_7z": false},
            {"label": "My mirror", "base_url": "https://example.test", "layout": "flat_tiff"}
        ]"#).unwrap();
    let scratch = archive_scratch("source-migration");
    let manager = PopulationManager::with_sources(Some(scratch.clone()), sources);
    let restored = manager.sources();
    assert!(!restored[0].enabled);
    assert_eq!(restored[0].label, "My upstream");
    assert_eq!(
        population_source_tiff_url(&restored[0], "USA", "usa"),
        "https://data.source.coop/wfp/wp-pop-icunadj/usa/usa_ppp_2020_UNadj_constrained.tif"
    );
    assert_eq!(restored[1].base_url, "https://example.test");
    drop(manager);
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
#[ignore = "requires downloaded constrained country COGs in worldpop_tiles"]
fn staged_constrained_cogs_decode() {
    let staging = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join("worldpop_tiles");
    let mut checked = 0;
    for entry in std::fs::read_dir(staging).expect("tile staging directory") {
        let path = entry.unwrap().path();
        let Some(iso3) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix("_ppp_2020_UNadj_constrained.tif"))
        else {
            continue;
        };
        let tile = PopulationManager::load_tile_from_disk(&path, iso3, "staged")
            .unwrap_or_else(|| panic!("{} must load", path.display()));
        let chunk = tile
            .decoder
            .lock()
            .unwrap()
            .read_chunk(0)
            .unwrap_or_else(|error| panic!("{} must decode: {error}", path.display()));
        assert!(matches!(chunk, tiff::decoder::DecodingResult::F32(values) if !values.is_empty()));
        checked += 1;
    }
    assert!(
        checked > 0,
        "download at least one constrained country tile"
    );
}

/// A mirror is user-configurable and its archives are unsigned, so an entry
/// name is attacker-controlled input: a relative name can climb out of the
/// destination, and `Path::join` replaces the destination outright when the
/// entry is absolute. This pins our own guard rather than trusting the
/// containment `sevenz_rust2` also performs.
#[test]
fn an_archive_entry_can_never_escape_the_extraction_directory() {
    for hostile in [
        "../evil",
        "../../evil",
        "a/../../evil",
        "/etc/cron.d/evil",
        "",
        ".",
    ] {
        assert!(
            !entry_name_is_contained(hostile),
            "{hostile:?} must be refused"
        );
    }

    #[cfg(windows)]
    for hostile in [
        r"..\evil",
        r"..\..\Startup\evil.exe",
        r"C:\Windows\System32\evil.dll",
        r"\server\share\evil",
    ] {
        assert!(
            !entry_name_is_contained(hostile),
            "{hostile:?} must be refused"
        );
    }

    assert!(entry_name_is_contained("usa_ppp_2020.tif"));
    assert!(entry_name_is_contained("nested/usa_ppp_2020.tif"));
    // A leading `./` is not an escape, and refusing it would fail an
    // otherwise honest archive.
    assert!(entry_name_is_contained("./usa_ppp_2020.tif"));
}

fn archive_scratch(label: &str) -> PathBuf {
    let scratch = std::env::temp_dir().join(format!(
        "ridgecast-population-archive-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("scratch directory");
    scratch
}

/// Packs `entries` into a real 7z archive with the encoder that
/// dev-dependencies pull in (the shipped binary stays decode-only). Entry
/// names are written verbatim, so a test can craft one that traverses.
fn write_archive(path: &Path, entries: &[(&str, &[u8])]) {
    let mut writer = sevenz_rust2::ArchiveWriter::create(path).expect("create archive");
    for (name, content) in entries {
        writer
            .push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file(name),
                Some(std::io::Cursor::new(*content)),
            )
            .expect("push archive entry");
    }
    writer.finish().expect("finish archive");
}

/// The decoder set is hand-picked in `Cargo.toml`, so dropping one the
/// mirror actually uses would otherwise only surface against the live
/// mirror, mid-download. Packing and unpacking a real archive keeps that
/// failure here: `ArchiveWriter` defaults to LZMA2, which is both what the
/// mirror ships and the one codec we cannot switch off.
#[test]
fn a_packed_archive_round_trips_through_extraction() {
    // Both spellings of a plain relative entry. `./name` is what some
    // packers emit, and reading it as an escape would fail the download of
    // an entirely honest archive.
    for entry_name in ["usa_ppp_2020.tif", "./usa_ppp_2020.tif"] {
        let scratch = archive_scratch("roundtrip");
        let archive = scratch.join("usa_worldpop.7z");
        let raster: &[u8] = b"not a real raster, but it is real 7z payload";
        write_archive(&archive, &[(entry_name, raster)]);

        let extract_dir = scratch.join("extracted");
        extract_population_archive(&archive, &extract_dir)
            .unwrap_or_else(|error| panic!("{entry_name:?} should extract, got {error}"));

        let extracted = extract_dir.join("usa_ppp_2020.tif");
        assert_eq!(
            std::fs::read(&extracted).expect("extracted raster is readable"),
            raster,
        );
        assert_eq!(
            locate_extracted_tiff(&extract_dir, std::ffi::OsStr::new("usa_ppp_2020.tif")),
            Some(extracted),
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }
}

/// [`an_archive_entry_can_never_escape_the_extraction_directory`] pins the
/// predicate in isolation; this drives a genuinely hostile archive through
/// the real extraction path, so the guard has to be wired into it and not
/// merely defined. Our check or the containment inside `sevenz_rust2` may
/// be the layer that refuses — what matters is that the extraction fails
/// and nothing lands beside the destination.
#[test]
fn a_hostile_archive_never_writes_outside_the_extraction_directory() {
    let scratch = archive_scratch("hostile");
    let archive = scratch.join("usa_worldpop.7z");
    write_archive(&archive, &[("../escaped.tif", b"escaped payload")]);

    let extract_dir = scratch.join("extracted");
    let error = extract_population_archive(&archive, &extract_dir)
        .expect_err("an entry that traverses out of the destination must be refused");
    assert!(!error.is_empty(), "refusal should explain itself");

    let escaped = scratch.join("escaped.tif");
    assert!(!escaped.exists(), "entry escaped to {}", escaped.display());
    assert!(!extract_dir.join("escaped.tif").exists());

    let _ = std::fs::remove_dir_all(&scratch);
}

/// A partial only ever belongs to the URL that produced it. The fallback
/// chain walks several mirrors and each serves its own byte stream for the
/// same country, so continuing mirror B from mirror A's offset would
/// splice two files into a raster that silently decodes to nonsense.
#[test]
fn a_partial_is_only_resumed_against_the_url_that_wrote_it() {
    let scratch = archive_scratch("resume-url");
    let tmp = scratch.join("can_ppp_2020.tif.tmp");
    std::fs::write(&tmp, vec![0u8; 4096]).expect("partial");
    write_partial_source(&tmp, "https://mirror-a.test/can_ppp_2020.tif", Some(8192));

    assert_eq!(
        resumable_partial_bytes(&tmp, "https://mirror-a.test/can_ppp_2020.tif"),
        4096,
        "the mirror that wrote the partial should continue it"
    );
    assert_eq!(
        resumable_partial_bytes(&tmp, "https://mirror-b.test/can_ppp_2020.tif"),
        0,
        "a different mirror must start from zero"
    );
    assert!(
        !tmp.exists(),
        "the unusable partial should be discarded, not left to be appended to"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

/// Nothing records the sidecar for a partial written by an older build, and
/// a bare `.tmp` of unknown provenance is not safe to continue.
#[test]
fn a_partial_without_a_sidecar_is_discarded() {
    let scratch = archive_scratch("resume-orphan");
    let tmp = scratch.join("can_ppp_2020.tif.tmp");
    std::fs::write(&tmp, vec![0u8; 4096]).expect("partial");

    assert_eq!(
        resumable_partial_bytes(&tmp, "https://mirror.test/can.tif"),
        0
    );
    assert!(!tmp.exists(), "an orphaned partial should be cleared away");

    let _ = std::fs::remove_dir_all(&scratch);
}

/// A partial longer than the finished file cannot be a prefix of it, so it
/// is corrupt rather than resumable.
#[test]
fn a_partial_longer_than_the_finished_file_is_discarded() {
    let scratch = archive_scratch("resume-overrun");
    let tmp = scratch.join("can_ppp_2020.tif.tmp");
    let url = "https://mirror.test/can_ppp_2020.tif";
    std::fs::write(&tmp, vec![0u8; 8192]).expect("partial");
    write_partial_source(&tmp, url, Some(4096));

    assert_eq!(resumable_partial_bytes(&tmp, url), 0);
    assert!(!tmp.exists());

    let _ = std::fs::remove_dir_all(&scratch);
}

/// A sidecar from a server that sent no length still identifies the URL, so
/// the partial stays resumable; only the completeness check goes unused.
#[test]
fn a_partial_with_no_recorded_total_is_still_resumable() {
    let scratch = archive_scratch("resume-nolen");
    let tmp = scratch.join("can_ppp_2020.tif.tmp");
    let url = "https://mirror.test/can_ppp_2020.tif";
    std::fs::write(&tmp, vec![0u8; 4096]).expect("partial");
    write_partial_source(&tmp, url, None);

    assert_eq!(read_partial_source(&tmp), Some((url.to_string(), None)));
    assert_eq!(resumable_partial_bytes(&tmp, url), 4096);

    let _ = std::fs::remove_dir_all(&scratch);
}

/// `discard_partial` has to take the sidecar with it. A sidecar left behind
/// would vouch for a `.tmp` that a later attempt recreates from byte zero,
/// which is the splice this whole mechanism exists to prevent.
#[test]
fn discarding_a_partial_removes_its_sidecar() {
    let scratch = archive_scratch("resume-discard");
    let tmp = scratch.join("can_ppp_2020.tif.tmp");
    std::fs::write(&tmp, vec![0u8; 16]).expect("partial");
    write_partial_source(&tmp, "https://mirror.test/can_ppp_2020.tif", Some(32));

    discard_partial(&tmp);

    assert!(!tmp.exists());
    assert!(!partial_source_path(&tmp).exists());

    let _ = std::fs::remove_dir_all(&scratch);
}

/// `Content-Length` on a 206 describes only the slice served, so the
/// completeness check reads the whole-file length from `Content-Range`.
/// Getting this wrong would either reject a finished download or cache a
/// truncated raster.
#[test]
fn the_whole_file_length_is_read_from_content_range() {
    assert_eq!(
        content_range_total("bytes 1000-1999/4011468120"),
        Some(4_011_468_120)
    );
    assert_eq!(content_range_total("bytes 0-0/1"), Some(1));
    // A server that does not know the total writes `*`; the transfer is
    // then left unverified rather than reported as incomplete.
    assert_eq!(content_range_total("bytes 1000-1999/*"), None);
    assert_eq!(content_range_total("bytes */1234"), Some(1234));
    assert_eq!(content_range_total("nonsense"), None);
    assert_eq!(content_range_total(""), None);
}

#[test]
fn test_country_code_resolution() {
    // Major cities around the world
    assert_eq!(country_code_for_point(40.7128, -74.0060), Some("USA")); // New York
    assert_eq!(country_code_for_point(34.0522, -118.2437), Some("USA")); // Los Angeles
    assert_eq!(country_code_for_point(47.6062, -122.3321), Some("USA")); // Seattle
    assert_eq!(country_code_for_point(21.3069, -157.8583), Some("USA")); // Honolulu, Hawaii
    assert_eq!(country_code_for_point(61.2181, -149.9003), Some("USA")); // Anchorage, Alaska
    assert_eq!(country_code_for_point(43.6532, -79.3832), Some("CAN")); // Toronto
    assert_eq!(country_code_for_point(49.2827, -123.1207), Some("CAN")); // Vancouver
    assert_eq!(country_code_for_point(19.4326, -99.1332), Some("MEX")); // Mexico City
    assert_eq!(country_code_for_point(51.5074, -0.1278), Some("GBR")); // London
    assert_eq!(country_code_for_point(53.3498, -6.2603), Some("IRL")); // Dublin
    assert_eq!(country_code_for_point(-33.8688, 151.2093), Some("AUS")); // Sydney
    assert_eq!(country_code_for_point(-37.8136, 144.9631), Some("AUS")); // Melbourne
    assert_eq!(country_code_for_point(52.5200, 13.4050), Some("DEU")); // Berlin
    assert_eq!(country_code_for_point(48.8566, 2.3522), Some("FRA")); // Paris
    assert_eq!(country_code_for_point(35.6762, 139.6503), Some("JPN")); // Tokyo

    // Ocean points return None
    assert_eq!(country_code_for_point(0.0, 0.0), None);
    assert_eq!(country_code_for_point(30.0, -40.0), None);

    // Bounds test
    let conus_bounds = RasterBounds {
        west: -122.5,
        east: -122.0,
        south: 47.0,
        north: 47.8,
    };
    let codes = country_codes_for_bounds(&conus_bounds);
    assert!(codes.contains(&"USA"));
}

#[test]
fn international_source_fallback() {
    // Isolate global download policy, source overrides and cache generations.
    const CHILD: &str = "RIDGECAST_INTERNATIONAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env_remove("RIDGECAST_WORLDPOP_MIRROR")
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{log} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use crate::engine::source_health::{AreaDataRequest, availability_for_area};
    use crate::offline_task::{Geometry, Point, Requirements};
    let root = tempfile::tempdir().unwrap();
    let sources = ["mirror", "fallback"].map(|name| {
        PopulationSource::new(
            name,
            format!("https://{name}.example"),
            PopulationSourceLayout::FlatTiff,
            false,
        )
    });
    let population =
        PopulationManager::with_sources(Some(root.path().join("pop")), sources.to_vec());
    let points = [37., 56., 20.].map(|lat| Point {
        lat: lat + 0.5,
        lon: -99.5,
    });
    for (point, country) in points.iter().zip(["USA", "CAN", "MEX"]) {
        let mut attempts = 0;
        let tile = population.fetch_with(country, |_, url, _, tmp, _| {
            attempts += 1;
            if country == "MEX" {
                return Err(delivery::PopulationDownloadError::Missing("No tile".into()));
            }
            if country == "CAN" && url.starts_with("https://mirror.example/") {
                std::fs::write(tmp, b"bad TIFF").unwrap();
            } else {
                write_population_at(
                    tmp,
                    if country == "CAN" { 0. } else { 42. },
                    point.lon - 0.5,
                    point.lat + 0.5,
                );
            }
            Ok(())
        });
        assert_eq!(attempts, if country == "USA" { 1 } else { 2 });
        assert_eq!(tile.is_some(), country != "MEX");
    }
    population
        .fetch_with("JPN", |_, _, _, tmp, _| {
            write_population_at(tmp, -99999., 139., 36.);
            Ok(())
        })
        .unwrap();
    let ticket = crate::engine::download_tracker::begin_download().unwrap();
    crate::engine::download_tracker::cancel_all();
    let canceled =
        crate::engine::source_health::Source::new("population", "https://canceled.example");
    canceled.record_download(&population.country_path("USA"), false, ticket.generation());
    crate::engine::download_tracker::set_offline(true);
    let terrain = crate::engine::terrain::TerrainManager::with_config(
        Some(root.path().join("dem")),
        Default::default(),
    );
    let cover = crate::engine::landcover::LandCoverManager::new(Some(root.path().join("cover")));
    let request = Requirements {
        geometry: Geometry::Links {
            pairs: points
                .map(|p| {
                    [
                        p,
                        Point {
                            lon: p.lon + 0.01,
                            ..p
                        },
                    ]
                })
                .to_vec(),
            spacing_m: 5000.,
        },
        population: true,
        measured_surfaces: true,
        ..Default::default()
    };
    let report =
        crate::offline_task::check(&request, &terrain, &cover, &population, &Default::default())
            .unwrap();
    let rows = availability_for_area(&AreaDataRequest { report: &report });
    let find = |code: &str| rows.iter().find(|r| r.country == Some(code)).unwrap();
    let mirror_ok = find("USA").provider == "https://mirror.example" && !find("USA").fallback;
    let fallback_ok = find("CAN").provider == "https://fallback.example" && find("CAN").fallback;
    let missing_country_population = find("MEX").sample_density;
    assert!(mirror_ok && fallback_ok && missing_country_population.is_none());
    assert_eq!(find("CAN").sample_density, Some(0.));
    assert!(find("USA").sample_density.unwrap() > 0.);
    assert_eq!(find("USA").valid, 4);
    assert_eq!(find("USA").requested, 6);
    for layer in [
        "terrain",
        "categorical_land_cover",
        "measured_surfaces",
        "population",
    ] {
        assert!(
            rows.iter()
                .any(|r| r.dataset == layer && r.checked_at.is_some())
        );
    }
    international_source_gaps(root.path(), &population, &cover);
    // A local candidate can be well-formed yet differ from a pinned manifest.
    // Use a single-country complete layer so replay must compare the file hashes.
    let mut task = request.clone();
    if let Geometry::Links { pairs, .. } = &mut task.geometry {
        pairs.truncate(1);
    }
    use crate::offline_verification::{OfflineAreaManifest, State, verify_offline};
    let manifest = OfflineAreaManifest::new(&task, &terrain, &cover, &population);
    let control = Default::default();
    let previous = verify_offline(&manifest, &control)
        .unwrap()
        .verification
        .unwrap();
    assert_eq!(previous.layers["population"], State::Verified);
    let path = population.country_path("USA");
    let original = std::fs::read(&path).unwrap();
    write_population_at(&path, 7., -100., 38.);
    let candidate = verify_offline(&manifest, &control).unwrap();
    let changed = availability_for_area(&AreaDataRequest { report: &candidate });
    assert!(
        !changed
            .iter()
            .find(|r| r.country == Some("USA"))
            .unwrap()
            .downloaded
    );
    let replay = manifest.replay(&previous);
    assert_eq!(
        verify_offline(&replay, &control)
            .unwrap()
            .verification
            .unwrap()
            .layers["population"],
        State::Stale
    );
    std::fs::write(path, original).unwrap();
    assert_eq!(
        verify_offline(&replay, &control)
            .unwrap()
            .verification
            .unwrap()
            .layers["population"],
        State::Verified
    );

    let mut area = crate::offline_area::OfflineArea::default();
    area.select(RasterBounds {
        west: -99.6,
        east: -99.4,
        south: 37.4,
        north: 37.6,
    });
    let (terrain, cover, population) = (Arc::new(terrain), Arc::new(cover), Arc::new(population));
    let settings = crate::engine::propagation::settings();
    let (tx, rx) = std::sync::mpsc::channel();
    area.sample_sources(
        terrain.clone(),
        cover.clone(),
        population.clone(),
        settings.clone(),
        crate::jobs::Wake::new(move || {
            let _ = tx.send(());
        }),
    );
    rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
    area.poll_samples(&terrain, &cover, &population, &settings);
    assert!(
        area.samples.iter().any(|s| s.country == Some("USA")
            && s.downloaded
            && s.local == crate::offline_task::Status::Ready),
        "{:?} {:?}",
        area.samples,
        area.error
    );
    population.update_sources(vec![]);
    area.poll_samples(&terrain, &cover, &population, &settings);
    assert!(area.samples.is_empty());
    assert_eq!(
        crate::engine::source_health::TEST_REQUESTS.load(Ordering::Relaxed),
        0
    );
}

fn international_source_gaps(
    root: &Path,
    population: &PopulationManager,
    cover: &crate::engine::landcover::LandCoverManager,
) {
    use crate::engine::{
        source_health::{AreaDataRequest, availability_for_area},
        terrain::{TerrainManager, TerrainManagerConfig},
    };
    use crate::offline_task::{Geometry, MAX_POPULATION_COUNTRIES, Point, Requirements};
    let dir = root.join("fallback");
    let tile = dir.join("glo30/Copernicus_DSM_COG_10_N35_00_E139_00_DEM.tif");
    std::fs::create_dir_all(tile.parent().unwrap()).unwrap();
    write_population_at(&tile, 38., 139., 36.);
    let check = |gedtm, points| {
        let terrain = TerrainManager::with_config(
            Some(dir.clone()),
            TerrainManagerConfig {
                enable_gedtm30: gedtm,
                enable_glo30: true,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let task = Requirements {
            geometry: Geometry::Links {
                pairs: vec![points],
                spacing_m: 10_000_000.,
            },
            population: true,
            land_cover: false,
            ..Default::default()
        };
        let report =
            crate::offline_task::check(&task, &terrain, cover, population, &Default::default())
                .unwrap();
        availability_for_area(&AreaDataRequest { report: &report })
    };
    let japan = [
        Point {
            lat: 35.5,
            lon: 139.5,
        },
        Point {
            lat: 35.51,
            lon: 139.51,
        },
    ];
    for enabled in [false, true] {
        let rows = check(enabled, japan);
        let dem = rows.iter().find(|r| r.dataset == "terrain").unwrap();
        assert_eq!(dem.provider, "GLO-30");
        assert_eq!(dem.fallback, enabled);
        let pop = rows.iter().find(|r| r.country == Some("JPN")).unwrap();
        assert!(pop.downloaded && !pop.skipped && pop.sample_density.is_none());
        assert_eq!(pop.provider, "https://mirror.example");
        assert_eq!(pop.valid, 0);
    }
    let rows = check(
        false,
        [
            Point {
                lat: 32.,
                lon: -11.,
            },
            Point { lat: 70., lon: 40. },
        ],
    );
    let countries: Vec<_> = rows.iter().filter(|r| r.country.is_some()).collect();
    assert!(countries.len() > MAX_POPULATION_COUNTRIES);
    for (i, row) in countries.iter().enumerate() {
        assert_eq!(row.skipped, i >= MAX_POPULATION_COUNTRIES);
        if row.skipped {
            assert!(row.checked_at.is_none() && row.sample_density.is_none());
        }
    }
}
