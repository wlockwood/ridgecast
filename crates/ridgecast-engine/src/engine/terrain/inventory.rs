//! What terrain data is actually sitting in the on-disk cache.
//!
//! The providers each own an in-memory view of the tiles this session has
//! touched (see `fetcher::TileStore::statuses`), which says nothing about
//! tiles downloaded in an earlier run. The tile manager needs the other half:
//! every file on disk, with enough about it to answer "what is this, where did
//! it come from, and is it worth keeping?" without decoding a single raster.
//!
//! Everything here walks the filesystem, so it must run off the UI thread.

use super::{ElevationSource, RasterBounds, gedtm, glo30, legacy_hgt, us3dep, us3dep_s3};
use crate::engine::geodata_sources::MirrorEndpoint;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The endpoint lists a re-download would work through, so `source_uri`
/// reports the mirror the user actually configured rather than the compiled
/// default they may have reordered, edited, or disabled.
pub struct MirrorPreferences<'a> {
    pub us3dep_s3: &'a [MirrorEndpoint],
    pub glo30: &'a [MirrorEndpoint],
}

/// Meters per degree of latitude, the constant the rest of the terrain code
/// uses for the same conversion.
const METERS_PER_DEGREE: f64 = 111_320.0;

/// One terrain tile held on disk.
#[derive(Clone, Debug)]
pub struct CachedTile {
    pub source: ElevationSource,
    pub bounds: RasterBounds,
    pub path: PathBuf,
    pub file_bytes: u64,
    /// When the file was written, which for a cached tile is when its download
    /// committed. `None` on a filesystem that does not report modification
    /// times.
    pub retrieved_at: Option<SystemTime>,
    /// Pixel grid of the raster, as `(width, height)`.
    pub grid: (u32, u32),
    /// Ground sample distance along the latitude axis, in meters. Derived from
    /// the tile's extent and grid rather than assumed, so a tile downloaded
    /// under different settings reports what it actually holds.
    pub resolution_m: f64,
    /// Where a re-download would fetch this tile from.
    pub source_uri: String,
}

impl CachedTile {
    /// Ground size of the tile, as `(width, height)` in meters. Width is taken
    /// at the tile's mid-latitude, where a degree of longitude is shortest
    /// enough of the time to be the honest figure.
    pub fn ground_size_m(&self) -> (f64, f64) {
        let mid_lat = (self.bounds.south + self.bounds.north) * 0.5;
        (
            self.bounds.width_degrees().abs()
                * METERS_PER_DEGREE
                * mid_lat.to_radians().cos().abs(),
            self.bounds.height_degrees().abs() * METERS_PER_DEGREE,
        )
    }
}

/// Every terrain tile under `cache_dir`, across all four sources.
///
/// Sources the user has disabled are included: their tiles still occupy disk,
/// which is exactly what the tile manager exists to show.
pub fn scan(cache_dir: &Path, mirrors: &MirrorPreferences<'_>) -> Vec<CachedTile> {
    let mut tiles = Vec::new();
    for source in [
        ElevationSource::Us3dep,
        ElevationSource::Us3depS3,
        ElevationSource::Gedtm30,
        ElevationSource::Glo30,
        ElevationSource::LegacyHgt,
    ] {
        collect(cache_dir, source, mirrors, &mut tiles);
    }
    tiles
}

/// Appends one source's tiles to `out`. A missing directory or unreadable entry is
/// skipped silently: an empty cache is a normal state.
fn collect(
    cache_dir: &Path,
    source: ElevationSource,
    mirrors: &MirrorPreferences<'_>,
    out: &mut Vec<CachedTile>,
) {
    let Some(subdirectory) = cache_subdirectory(source) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(cache_dir.join(subdirectory)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(bounds) = bounds_from_cache_file_name(source, name) else {
            // Partial downloads (`.tmp`) and anything else the providers did
            // not write land here.
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let file_bytes = metadata.len();
        let grid = tile_grid(source, bounds, &entry.path(), file_bytes);
        out.push(CachedTile {
            source,
            bounds,
            path: entry.path(),
            file_bytes,
            retrieved_at: metadata.modified().ok(),
            grid,
            resolution_m: bounds.height_degrees().abs() * METERS_PER_DEGREE
                / f64::from(grid.1.max(1)),
            source_uri: source_uri(source, bounds, mirrors),
        });
    }
}

/// Deletes a cached tile file. The decoded copy in memory is dropped
/// separately by `TerrainManager::delete_cached_tiles`, which owns the
/// providers.
pub(crate) fn delete_file(tile: &CachedTile) -> Result<(), String> {
    match std::fs::remove_file(&tile.path) {
        Ok(()) => Ok(()),
        // Already gone is the outcome the caller wanted.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{}: {error}",
            tile.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| tile.path.display().to_string())
        )),
    }
}

fn cache_subdirectory(source: ElevationSource) -> Option<&'static str> {
    match source {
        ElevationSource::Us3dep => Some(us3dep::CACHE_SUBDIR),
        ElevationSource::Us3depS3 => Some(us3dep_s3::CACHE_SUBDIR),
        ElevationSource::Gedtm30 => Some(gedtm::CACHE_SUBDIR),
        ElevationSource::Glo30 => Some(glo30::CACHE_SUBDIR),
        ElevationSource::LegacyHgt => Some(legacy_hgt::CACHE_SUBDIR),
        // Not a downloaded source: a constant substituted where nothing else
        // answered.
        ElevationSource::LocalDem | ElevationSource::Fallback => None,
    }
}

/// Each downloaded source's cache subdirectory, paired with the source it holds.
pub(crate) fn coverage_sources() -> [(&'static str, ElevationSource); 5] {
    [
        (us3dep::CACHE_SUBDIR, ElevationSource::Us3dep),
        (us3dep_s3::CACHE_SUBDIR, ElevationSource::Us3depS3),
        (gedtm::CACHE_SUBDIR, ElevationSource::Gedtm30),
        (glo30::CACHE_SUBDIR, ElevationSource::Glo30),
        (legacy_hgt::CACHE_SUBDIR, ElevationSource::LegacyHgt),
    ]
}

/// The tile extent a cache file name encodes for `source`, or `None` if that source
/// does not write files of that name (partial downloads, other sources' files).
pub(crate) fn bounds_from_cache_file_name(
    source: ElevationSource,
    name: &str,
) -> Option<RasterBounds> {
    match source {
        ElevationSource::Us3dep => us3dep::Us3depProvider::bounds_from_cache_file_name(name),
        ElevationSource::Us3depS3 => us3dep_s3::Us3depS3Provider::bounds_from_cache_file_name(name),
        ElevationSource::Gedtm30 => gedtm::GedtmProvider::bounds_from_cache_file_name(name),
        ElevationSource::Glo30 => glo30::Glo30Provider::bounds_from_cache_file_name(name),
        ElevationSource::LegacyHgt => {
            legacy_hgt::LegacyHgtProvider::bounds_from_cache_file_name(name)
        }
        ElevationSource::LocalDem | ElevationSource::Fallback => None,
    }
}

fn source_uri(
    source: ElevationSource,
    bounds: RasterBounds,
    mirrors: &MirrorPreferences<'_>,
) -> String {
    match source {
        ElevationSource::Us3dep => us3dep::Us3depProvider::source_uri(bounds),
        ElevationSource::Us3depS3 => {
            us3dep_s3::Us3depS3Provider::source_uri(bounds, mirrors.us3dep_s3)
        }
        ElevationSource::Gedtm30 => gedtm::SOURCE_URL.to_string(),
        ElevationSource::Glo30 => glo30::Glo30Provider::source_uri(bounds, mirrors.glo30),
        ElevationSource::LegacyHgt => legacy_hgt::LegacyHgtProvider::source_uri(bounds),
        ElevationSource::LocalDem | ElevationSource::Fallback => String::new(),
    }
}

/// Pixel grid of a cached tile, without decoding it.
///
/// Three of the four sources are fixed-size products, so their grid follows
/// from the source alone. The `.hgt` format is a headerless square of big-endian
/// `i16`, so its side falls out of the file size exactly.
fn tile_grid(
    source: ElevationSource,
    bounds: RasterBounds,
    path: &Path,
    file_bytes: u64,
) -> (u32, u32) {
    match source {
        ElevationSource::Us3dep => us3dep::Us3depProvider::cached_tile_grid(bounds),
        ElevationSource::Us3depS3 => (us3dep_s3::TILE_PX, us3dep_s3::TILE_PX),
        ElevationSource::Gedtm30 => (4000, 4000),
        ElevationSource::Glo30 => (glo30::TILE_PX, glo30::TILE_PX),
        ElevationSource::LegacyHgt => {
            // A compressed tile's file size no longer encodes its side, so assume the
            // 1-arc-second product (the only one the app downloads compressed).
            let mut header = [0u8; 4];
            if std::fs::File::open(path)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header))
                .is_ok()
                && super::blob::is_compressed(&header)
            {
                return (3601, 3601);
            }
            let side = ((file_bytes / 2) as f64).sqrt().round() as u32;
            (side.max(1), side.max(1))
        }
        ElevationSource::LocalDem | ElevationSource::Fallback => (0, 0),
    }
}

/// Reads a `N47`/`W123`-style hemisphere-and-degrees field, in either case.
pub(crate) fn signed_degrees(text: &str, positive: char, negative: char) -> Option<i32> {
    if !text.is_ascii() {
        return None;
    }
    let mut characters = text.chars();
    let hemisphere = characters.next()?.to_ascii_uppercase();
    let degrees: i32 = characters.as_str().parse().ok()?;
    if hemisphere == positive.to_ascii_uppercase() {
        Some(degrees)
    } else if hemisphere == negative.to_ascii_uppercase() {
        Some(-degrees)
    } else {
        None
    }
}

/// Reads a `N47W123`-style corner into `(latitude, longitude)` degrees. The
/// field widths (two digits of latitude, three of longitude) are what make the
/// unseparated form unambiguous.
pub(crate) fn corner_degrees(name: &str) -> Option<(i32, i32)> {
    if name.len() != 7 || !name.is_ascii() {
        return None;
    }
    let latitude = name.get(..3)?;
    let longitude = name.get(3..)?;
    Some((
        signed_degrees(latitude, 'N', 'S')?,
        signed_degrees(longitude, 'E', 'W')?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corner_names_round_trip_through_both_hemispheres() {
        assert_eq!(corner_degrees("N47W123"), Some((47, -123)));
        assert_eq!(corner_degrees("n14e144"), Some((14, 144)));
        assert_eq!(corner_degrees("s14w171"), Some((-14, -171)));
        // Anything that is not exactly two degrees of latitude and three of
        // longitude cannot be read unambiguously, so it is not read at all.
        assert_eq!(corner_degrees("N4W123"), None);
        assert_eq!(corner_degrees("X47W123"), None);
        // Non-ASCII and multi-byte filenames must return None without panicking at any byte boundary
        assert_eq!(corner_degrees("N4é123"), None);
        assert_eq!(corner_degrees("é47W12"), None);
        assert_eq!(corner_degrees("N47W12é"), None);
        assert_eq!(corner_degrees("N47é123"), None);
        assert_eq!(corner_degrees("N47Wé23"), None);
    }

    /// Each provider must recognize its own file names and no one else's,
    /// or the tile manager would attribute a tile to the wrong source.
    #[test]
    fn every_source_claims_only_its_own_cache_files() {
        let names = [
            (
                ElevationSource::Us3dep,
                "3dep_v2_-123.00000_47.00000_-122.89220_47.10780.tif",
            ),
            (ElevationSource::Us3depS3, "USGS_13_n48w123.tif"),
            (
                ElevationSource::Glo30,
                "Copernicus_DSM_COG_10_N47_00_W123_00_DEM.tif",
            ),
            (ElevationSource::LegacyHgt, "N47W123.hgt"),
        ];

        for (owner, name) in names {
            for (source, _) in names {
                let parsed = bounds_from_cache_file_name(source, name);
                assert_eq!(
                    parsed.is_some(),
                    source == owner,
                    "{} parsed {name} as {:?}",
                    source.label(),
                    parsed.map(|b| (b.west, b.south)),
                );
            }
            // A partial download must never be listed as a finished tile.
            assert!(bounds_from_cache_file_name(owner, "download.tmp").is_none());
            // Malformed non-ASCII filenames must be ignored safely without panicking.
            assert!(bounds_from_cache_file_name(owner, "N4é123.hgt").is_none());
        }
    }

    #[test]
    fn cache_file_names_recover_the_tile_extent() {
        let glo30 = bounds_from_cache_file_name(
            ElevationSource::Glo30,
            "Copernicus_DSM_COG_10_N47_00_W123_00_DEM.tif",
        )
        .expect("a GLO-30 file name");
        assert_eq!((glo30.west, glo30.south), (-123.0, 47.0));
        assert_eq!((glo30.east, glo30.north), (-122.0, 48.0));

        // USGS names its staged tiles by the north-west corner, so the file
        // says n48 while the tile spans 47..48.
        let s3 = bounds_from_cache_file_name(ElevationSource::Us3depS3, "USGS_13_n48w123.tif")
            .expect("a 3DEP-10m file name");
        assert_eq!((s3.west, s3.south), (-123.0, 47.0));
        assert_eq!((s3.east, s3.north), (-122.0, 48.0));

        // `.hgt` tiles are named for their south-west corner.
        let hgt = bounds_from_cache_file_name(ElevationSource::LegacyHgt, "N47W123.hgt")
            .expect("an SRTM file name");
        assert_eq!((hgt.west, hgt.south), (-123.0, 47.0));
    }

    #[test]
    fn an_hgt_tiles_grid_comes_out_of_its_file_size() {
        let bounds = RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        };
        let path = std::path::Path::new("not-compressed.hgt");
        let one_arc_second = 3601u64 * 3601 * 2;
        assert_eq!(
            tile_grid(ElevationSource::LegacyHgt, bounds, path, one_arc_second),
            (3601, 3601)
        );
        let three_arc_second = 1201u64 * 1201 * 2;
        assert_eq!(
            tile_grid(ElevationSource::LegacyHgt, bounds, path, three_arc_second),
            (1201, 1201)
        );
    }
}
