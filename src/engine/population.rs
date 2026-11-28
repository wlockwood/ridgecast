// The population manager exposes the query and revision API the coverage and
// service analyses will consume; it is built ahead of those callers, the same
// allowance `graph::models` carries for the same reason.
#![allow(dead_code)]

//! WorldPop Population Data Manager
//!
//! Downloads, caches, and queries WorldPop 2020 country-level population
//! UN-adjusted constrained rasters (GeoTIFF, ~100 m resolution). Raster headers
//! are loaded on workers and pixel chunks are decoded on demand into an LRU.
//!
//! ## Data Source
//! WorldPop UN-adjusted Constrained Population Counts 2020 — ~3 arc-second (~100 m)
//! resolution, WGS 84, float32 (people per pixel). CC-BY-4.0.
//! <https://source.coop/wfp/wp-pop-icunadj>

use crate::engine::geodata_sources::{
    PopulationSource, PopulationSourceLayout, default_population_sources, is_transport_secure,
};
use crate::engine::terrain::RasterBounds;
use directories::ProjectDirs;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// Constructs the population raster URL for a given base URL and ISO3 code.
/// Supports uppercase country directories and flat mirror layouts. All sources
/// must serve the UN-adjusted constrained variant.
pub fn build_worldpop_url(base_url: &str, iso3_upper: &str, iso3_lower: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.contains("releases/download") || base.ends_with("/flat") {
        format!("{}/{}_ppp_2020_UNadj_constrained.tif", base, iso3_lower)
    } else {
        format!(
            "{}/{}/{}_ppp_2020_UNadj_constrained.tif",
            base, iso3_upper, iso3_lower
        )
    }
}

fn build_flat_worldpop_url(base_url: &str, iso3_lower: &str) -> String {
    format!(
        "{}/{}_ppp_2020_UNadj_constrained.tif",
        base_url.trim_end_matches('/'),
        iso3_lower
    )
}

fn github_archive_stem(iso3_lower: &str) -> String {
    format!("{}_ppp_2020_UNadj_constrained", iso3_lower)
}

pub(crate) fn build_github_archive_part_url(base_url: &str, iso3_lower: &str, part: u16) -> String {
    format!(
        "{}/{}.7z.{part:03}",
        base_url.trim_end_matches('/'),
        github_archive_stem(iso3_lower)
    )
}

pub(crate) fn population_source_tiff_url(
    source: &PopulationSource,
    iso3_upper: &str,
    iso3_lower: &str,
) -> String {
    match source.layout {
        PopulationSourceLayout::FlatTiff | PopulationSourceLayout::GitHubRelease => {
            build_flat_worldpop_url(&source.base_url, iso3_lower)
        }
        PopulationSourceLayout::WorldPopDirectory => {
            build_worldpop_url(&source.base_url, iso3_upper, iso3_lower)
        }
        PopulationSourceLayout::SourceCooperativeDirectory => format!(
            "{}/{}/{}_ppp_2020_UNadj_constrained.tif",
            source.base_url.trim_end_matches('/'),
            iso3_lower,
            iso3_lower
        ),
    }
}

/// Approximate bounding box for ISO3 country raster discovery.
#[derive(Clone, Copy, Debug)]
pub struct CountryDef {
    pub iso3: &'static str,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

/// Country boxes, several per country for islands and exclaves. Order matters:
/// `country_code_for_point` returns the first match, so small boxes precede overlapping big ones.
pub const COUNTRY_BOUNDS: &[CountryDef] = &[
    // North America
    CountryDef {
        iso3: "USA",
        min_lat: 24.5,
        max_lat: 49.38,
        min_lon: -124.8,
        max_lon: -66.9,
    },
    CountryDef {
        iso3: "USA",
        min_lat: 51.2,
        max_lat: 71.5,
        min_lon: -179.2,
        max_lon: -129.9,
    },
    // Aleutian islands west of the antimeridian use positive longitudes.
    CountryDef {
        iso3: "USA",
        min_lat: 51.2,
        max_lat: 54.0,
        min_lon: 170.0,
        max_lon: 180.0,
    },
    CountryDef {
        iso3: "USA",
        min_lat: 18.9,
        max_lat: 28.5,
        min_lon: -178.4,
        max_lon: -154.8,
    },
    CountryDef {
        iso3: "USA",
        min_lat: 17.8,
        max_lat: 18.6,
        min_lon: -67.3,
        max_lon: -65.2,
    },
    CountryDef {
        iso3: "CAN",
        min_lat: 41.6,
        max_lat: 83.2,
        min_lon: -141.0,
        max_lon: -52.6,
    },
    CountryDef {
        iso3: "MEX",
        min_lat: 14.5,
        max_lat: 32.7,
        min_lon: -118.5,
        max_lon: -86.7,
    },
    // Europe
    CountryDef {
        iso3: "IRL",
        min_lat: 51.4,
        max_lat: 55.5,
        min_lon: -10.6,
        max_lon: -5.9,
    },
    CountryDef {
        iso3: "GBR",
        min_lat: 49.8,
        max_lat: 60.9,
        min_lon: -8.7,
        max_lon: 1.8,
    },
    CountryDef {
        iso3: "FRA",
        min_lat: 41.3,
        max_lat: 51.1,
        min_lon: -5.2,
        max_lon: 9.6,
    },
    // Bornholm's precise island box precedes overlapping mainland rectangles
    // so point-based country suggestions select Denmark.
    CountryDef {
        iso3: "DNK",
        min_lat: 54.9,
        max_lat: 55.4,
        min_lon: 14.6,
        max_lon: 15.2,
    },
    CountryDef {
        iso3: "DEU",
        min_lat: 47.2,
        max_lat: 55.1,
        min_lon: 5.8,
        max_lon: 15.1,
    },
    CountryDef {
        iso3: "ESP",
        min_lat: 35.9,
        max_lat: 43.8,
        min_lon: -9.3,
        max_lon: 3.4,
    },
    // Canary Islands, Ceuta and Melilla have data in the ESP country raster.
    CountryDef {
        iso3: "ESP",
        min_lat: 27.6,
        max_lat: 29.5,
        min_lon: -18.2,
        max_lon: -13.3,
    },
    CountryDef {
        iso3: "ESP",
        min_lat: 35.8,
        max_lat: 35.96,
        min_lon: -5.4,
        max_lon: -5.25,
    },
    CountryDef {
        iso3: "ESP",
        min_lat: 35.25,
        max_lat: 35.35,
        min_lon: -3.0,
        max_lon: -2.9,
    },
    CountryDef {
        iso3: "PRT",
        min_lat: 36.9,
        max_lat: 42.2,
        min_lon: -9.6,
        max_lon: -6.1,
    },
    // Azores and Madeira.
    CountryDef {
        iso3: "PRT",
        min_lat: 36.8,
        max_lat: 40.0,
        min_lon: -31.4,
        max_lon: -24.4,
    },
    CountryDef {
        iso3: "PRT",
        min_lat: 32.3,
        max_lat: 33.2,
        min_lon: -17.4,
        max_lon: -16.2,
    },
    CountryDef {
        iso3: "ITA",
        min_lat: 35.4,
        max_lat: 47.1,
        min_lon: 6.6,
        max_lon: 18.6,
    },
    CountryDef {
        iso3: "CHE",
        min_lat: 45.8,
        max_lat: 47.9,
        min_lon: 5.9,
        max_lon: 10.5,
    },
    CountryDef {
        iso3: "AUT",
        min_lat: 46.3,
        max_lat: 49.1,
        min_lon: 9.5,
        max_lon: 17.2,
    },
    CountryDef {
        iso3: "NLD",
        min_lat: 50.7,
        max_lat: 53.6,
        min_lon: 3.3,
        max_lon: 7.3,
    },
    CountryDef {
        iso3: "BEL",
        min_lat: 49.4,
        max_lat: 51.6,
        min_lon: 2.5,
        max_lon: 6.4,
    },
    CountryDef {
        iso3: "DNK",
        min_lat: 54.5,
        max_lat: 57.8,
        min_lon: 8.0,
        max_lon: 12.7,
    },
    CountryDef {
        iso3: "NOR",
        min_lat: 57.9,
        max_lat: 71.2,
        min_lon: 4.5,
        max_lon: 31.1,
    },
    CountryDef {
        iso3: "SWE",
        min_lat: 55.3,
        max_lat: 69.1,
        min_lon: 11.0,
        max_lon: 24.2,
    },
    CountryDef {
        iso3: "FIN",
        min_lat: 59.7,
        max_lat: 70.1,
        min_lon: 20.5,
        max_lon: 31.6,
    },
    CountryDef {
        iso3: "POL",
        min_lat: 49.0,
        max_lat: 54.9,
        min_lon: 14.1,
        max_lon: 24.2,
    },
    CountryDef {
        iso3: "CZE",
        min_lat: 48.5,
        max_lat: 51.1,
        min_lon: 12.0,
        max_lon: 18.9,
    },
    CountryDef {
        iso3: "SVK",
        min_lat: 47.7,
        max_lat: 49.7,
        min_lon: 16.8,
        max_lon: 22.6,
    },
    CountryDef {
        iso3: "ISL",
        min_lat: 63.3,
        max_lat: 66.6,
        min_lon: -24.6,
        max_lon: -13.4,
    },
    CountryDef {
        iso3: "GRC",
        min_lat: 34.8,
        max_lat: 41.8,
        min_lon: 19.3,
        max_lon: 28.3,
    },
    CountryDef {
        iso3: "ROU",
        min_lat: 43.6,
        max_lat: 48.3,
        min_lon: 20.2,
        max_lon: 29.7,
    },
    CountryDef {
        iso3: "HUN",
        min_lat: 45.7,
        max_lat: 48.6,
        min_lon: 16.1,
        max_lon: 22.9,
    },
    CountryDef {
        iso3: "UKR",
        min_lat: 44.3,
        max_lat: 52.4,
        min_lon: 22.1,
        max_lon: 40.3,
    },
    // Oceania
    CountryDef {
        iso3: "AUS",
        min_lat: -44.0,
        max_lat: -10.0,
        min_lon: 112.5,
        max_lon: 154.0,
    },
    // Lord Howe, Cocos and Christmas Island are separate populated parts of
    // the AUS raster. Do not stretch its discovery box across other countries.
    CountryDef {
        iso3: "AUS",
        min_lat: -31.7,
        max_lat: -31.4,
        min_lon: 159.0,
        max_lon: 159.2,
    },
    CountryDef {
        iso3: "AUS",
        min_lat: -12.3,
        max_lat: -11.7,
        min_lon: 96.8,
        max_lon: 97.1,
    },
    CountryDef {
        iso3: "AUS",
        min_lat: -10.6,
        max_lat: -10.3,
        min_lon: 105.5,
        max_lon: 105.8,
    },
    CountryDef {
        iso3: "NZL",
        min_lat: -47.5,
        max_lat: -34.0,
        min_lon: 166.0,
        max_lon: 178.8,
    },
    // Keep the Chatham Islands separate across the antimeridian; a single
    // NZL rectangle would incorrectly discover countries around the world.
    CountryDef {
        iso3: "NZL",
        min_lat: -44.6,
        max_lat: -43.5,
        min_lon: -176.9,
        max_lon: -175.7,
    },
    // Asia
    CountryDef {
        iso3: "JPN",
        min_lat: 24.0,
        max_lat: 45.6,
        min_lon: 122.9,
        max_lon: 153.0,
    },
    CountryDef {
        iso3: "KOR",
        min_lat: 33.0,
        max_lat: 38.7,
        min_lon: 124.5,
        max_lon: 130.0,
    },
    CountryDef {
        iso3: "TWN",
        min_lat: 21.8,
        max_lat: 25.4,
        min_lon: 119.9,
        max_lon: 122.1,
    },
    CountryDef {
        iso3: "IND",
        min_lat: 8.0,
        max_lat: 37.1,
        min_lon: 68.1,
        max_lon: 97.4,
    },
    CountryDef {
        iso3: "ISR",
        min_lat: 29.4,
        max_lat: 33.3,
        min_lon: 34.2,
        max_lon: 35.9,
    },
    CountryDef {
        iso3: "TUR",
        min_lat: 35.8,
        max_lat: 42.2,
        min_lon: 25.6,
        max_lon: 44.9,
    },
    CountryDef {
        iso3: "PHL",
        min_lat: 4.5,
        max_lat: 21.2,
        min_lon: 116.9,
        max_lon: 126.6,
    },
    CountryDef {
        iso3: "IDN",
        min_lat: -11.0,
        max_lat: 6.0,
        min_lon: 95.0,
        max_lon: 141.0,
    },
    CountryDef {
        iso3: "MYS",
        min_lat: 0.8,
        max_lat: 7.4,
        min_lon: 99.6,
        max_lon: 119.3,
    },
    CountryDef {
        iso3: "SGP",
        min_lat: 1.15,
        max_lat: 1.48,
        min_lon: 103.6,
        max_lon: 104.1,
    },
    CountryDef {
        iso3: "THA",
        min_lat: 5.6,
        max_lat: 20.5,
        min_lon: 97.3,
        max_lon: 105.7,
    },
    CountryDef {
        iso3: "VNM",
        min_lat: 8.5,
        max_lat: 23.4,
        min_lon: 102.1,
        max_lon: 109.5,
    },
    // South America
    CountryDef {
        iso3: "BRA",
        min_lat: -33.8,
        max_lat: 5.3,
        min_lon: -74.0,
        max_lon: -34.8,
    },
    CountryDef {
        iso3: "ARG",
        min_lat: -55.1,
        max_lat: -21.8,
        min_lon: -73.6,
        max_lon: -53.6,
    },
    CountryDef {
        iso3: "CHL",
        min_lat: -56.0,
        max_lat: -17.5,
        min_lon: -75.7,
        max_lon: -66.8,
    },
    CountryDef {
        iso3: "COL",
        min_lat: -4.3,
        max_lat: 12.5,
        min_lon: -79.1,
        max_lon: -66.8,
    },
    CountryDef {
        iso3: "PER",
        min_lat: -18.4,
        max_lat: -0.03,
        min_lon: -81.4,
        max_lon: -68.6,
    },
    // Africa
    CountryDef {
        iso3: "ZAF",
        min_lat: -34.9,
        max_lat: -22.1,
        min_lon: 16.4,
        max_lon: 33.0,
    },
];

/// Resolves an ISO3 country code for a geographic point.
///
/// Boxes overlap along borders, so the US/Canada and US/Mexico borders are first resolved by
/// hand-tuned latitude rules; everything else takes the first matching `COUNTRY_BOUNDS` box.
/// Approximate by design: use it to suggest which raster to fetch, not for legal borders.
/// `None` for non-finite input or points outside every box.
pub fn country_code_for_point(lat: f64, lon: f64) -> Option<&'static str> {
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    // Disambiguation for US / Canada border
    if (24.0..=72.0).contains(&lat) && (-142.0..=-52.0).contains(&lon) {
        if lat >= 49.0 && lon < -95.0 {
            return Some("CAN");
        }
        if lat < 49.0 && lon < -95.0 && lat >= 24.5 {
            return Some("USA");
        }
        if (-95.0..=-67.0).contains(&lon) {
            if (42.0..=45.3).contains(&lat) && (-83.1..=-78.9).contains(&lon) {
                if lat > 42.5 || lon < -82.4 {
                    return Some("CAN");
                }
            } else if lat >= 45.0 {
                return Some("CAN");
            } else if lat >= 24.5 {
                return Some("USA");
            }
        }
    }
    // Disambiguation for US / Mexico border
    if (14.0..=33.0).contains(&lat) && (-118.5..=-86.0).contains(&lon) {
        if lat < 25.5
            || (lat < 31.3 && lon > -111.0 && lon < -106.0)
            || (lat < 29.0 && lon >= -106.0)
        {
            return Some("MEX");
        }
        if lat >= 31.8 {
            return Some("USA");
        }
    }

    for def in COUNTRY_BOUNDS {
        if lat >= def.min_lat && lat <= def.max_lat && lon >= def.min_lon && lon <= def.max_lon {
            return Some(def.iso3);
        }
    }
    None
}

/// Returns all ISO3 country codes intersecting the given bounding box, deduplicated. If no box
/// overlaps, falls back to the country at the centre point (possibly none).
pub fn country_codes_for_bounds(bounds: &RasterBounds) -> Vec<&'static str> {
    let mut codes = Vec::new();
    for def in COUNTRY_BOUNDS {
        let overlaps = def.min_lon < bounds.east
            && def.max_lon > bounds.west
            && def.min_lat < bounds.north
            && def.max_lat > bounds.south;
        if overlaps && !codes.contains(&def.iso3) {
            codes.push(def.iso3);
        }
    }
    if codes.is_empty() {
        let mid_lat = (bounds.south + bounds.north) / 2.0;
        let mid_lon = (bounds.west + bounds.east) / 2.0;
        if let Some(code) = country_code_for_point(mid_lat, mid_lon) {
            codes.push(code);
        }
    }
    codes
}

/// Whether a configured population endpoint will be attempted.
///
/// The HTTPS requirement matters more here than for the raster mirrors: the
/// GitHub layout hands the response to a 7-Zip extractor, so a plaintext
/// endpoint lets an on-path attacker choose the bytes that
/// [`extract_population_archive`] unpacks.
fn source_is_usable(source: &PopulationSource) -> bool {
    if !source.enabled || source.base_url.trim().is_empty() {
        return false;
    }
    if !is_transport_secure(&source.base_url) {
        eprintln!(
            "[Population] Skipping {:?}: only https:// endpoints are used",
            source.label
        );
        return false;
    }
    true
}

enum PopulationDownloadError {
    Canceled,
    Failed(String),
    /// Failed against a source that ignored `Range` and answered a resume
    /// request with the whole file from byte zero. `data.worldpop.org`
    /// advertises `Accept-Ranges: bytes` and does exactly this. Retrying such a
    /// source re-transfers the same ground instead of converging, so the caller
    /// must move on rather than spend its remaining attempts.
    NotResumable(String),
}

/// One logical population download, carried across every mirror attempt and
/// every multipart archive part.
///
/// `bytes` is the running network total rather than a per-attempt count. The
/// tracker derives its transfer rate from the delta against the last published
/// figure, so restarting the count at zero when a mirror dies partway through
/// would walk the progress bar backwards and stall the rate at 0 B/s until the
/// replacement passed the abandoned mirror's high-water mark. Streaming updates
/// it in place, which keeps the total accurate even on the error paths.
struct PopulationTransfer<'a> {
    tile_id: &'a str,
    ticket: crate::engine::download_tracker::DownloadTicket,
    bytes: usize,
}

fn stream_population_response_to_file(
    response: reqwest::blocking::Response,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    stream_population_response_into(response, destination, transfer, false)
}

/// Streams a response body to `destination`, appending to an existing partial
/// when `append` is set.
///
/// `transfer.bytes` stays a count of bytes pulled over the network, so a
/// resumed transfer does not credit itself with the bytes an earlier attempt
/// already wrote. The tracker therefore reports the rate of the work actually
/// in progress rather than a spike at the moment a resume starts.
fn stream_population_response_into(
    mut response: reqwest::blocking::Response,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
    append: bool,
) -> Result<(), PopulationDownloadError> {
    use std::io::{Read, Write};

    if let Some(total) = response.content_length().map(|length| length as usize) {
        crate::engine::download_tracker::update_download_total_bytes(
            transfer.tile_id,
            transfer.bytes.saturating_add(total),
        );
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append)
        .open(destination)
        .map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to open temporary file: {error}"))
        })?;
    let mut buffer = vec![0u8; 256 * 1024];
    let mut reporter =
        crate::engine::download_tracker::ProgressReporter::new(transfer.ticket, transfer.tile_id);

    loop {
        match response.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                file.write_all(&buffer[..read]).map_err(|error| {
                    PopulationDownloadError::Failed(format!(
                        "failed to write temporary file: {error}"
                    ))
                })?;
                transfer.bytes = transfer.bytes.saturating_add(read);
                if !reporter.tick(transfer.bytes) {
                    return Err(PopulationDownloadError::Canceled);
                }
            }
            Err(error) => {
                return Err(PopulationDownloadError::Failed(format!(
                    "failed while reading response: {error}"
                )));
            }
        }
    }

    reporter.finish(transfer.bytes);
    Ok(())
}

/// Sidecar recording which URL a `.tmp` partial belongs to and how long the
/// finished file should be.
///
/// Without it a partial is unusable: the fallback chain walks several mirrors,
/// every one of them serves a different byte stream for the same country, and
/// resuming mirror B from the offset mirror A reached would splice two files
/// into a raster that decodes to nonsense. The sidecar makes a partial
/// resumable only against the exact URL that produced it, and anything else
/// starts from zero.
fn partial_source_path(temporary_path: &Path) -> PathBuf {
    let mut name = temporary_path.as_os_str().to_os_string();
    name.push(".source");
    PathBuf::from(name)
}

/// Records the sidecar as `<url>\n<total>\n`, with an empty second line when
/// the server did not say how long the finished file is.
fn write_partial_source(temporary_path: &Path, url: &str, expected_total: Option<u64>) {
    let total = expected_total.map_or_else(String::new, |bytes| bytes.to_string());
    let _ = std::fs::write(
        partial_source_path(temporary_path),
        format!("{url}\n{total}\n"),
    );
}

/// Parses the sidecar written by `write_partial_source`; `None` if missing or unreadable.
fn read_partial_source(temporary_path: &Path) -> Option<(String, Option<u64>)> {
    let content = std::fs::read_to_string(partial_source_path(temporary_path)).ok()?;
    let mut lines = content.lines();
    let url = lines.next()?.to_string();
    let total = lines
        .next()
        .and_then(|line| line.trim().parse::<u64>().ok());
    Some((url, total))
}

/// Size of a `.tmp` partial, or zero when there is none.
fn partial_bytes_on_disk(temporary_path: &Path) -> u64 {
    std::fs::metadata(temporary_path)
        .map(|metadata| metadata.len())
        .unwrap_or_default()
}

/// Deletes a partial and its sidecar, ignoring errors (a leftover is re-validated next time).
fn discard_partial(temporary_path: &Path) {
    let _ = std::fs::remove_file(temporary_path);
    let _ = std::fs::remove_file(partial_source_path(temporary_path));
}

/// Bytes of `temporary_path` that a fresh request for `url` may continue from.
fn resumable_partial_bytes(temporary_path: &Path, url: &str) -> u64 {
    let on_disk = partial_bytes_on_disk(temporary_path);
    if on_disk == 0 {
        return 0;
    }
    match read_partial_source(temporary_path) {
        Some((recorded_url, recorded_total)) if recorded_url == url => {
            // A partial that already claims to be longer than the finished
            // file is corrupt, not resumable.
            if recorded_total.is_some_and(|total| on_disk > total) {
                discard_partial(temporary_path);
                0
            } else {
                on_disk
            }
        }
        _ => {
            discard_partial(temporary_path);
            0
        }
    }
}

/// Length of the whole file from a `Content-Range` value such as
/// `bytes 1000-1999/4011468120`.
///
/// `Content-Length` on a 206 counts only the slice that was served, so the
/// completeness check has to read the total from here instead. A server is
/// allowed to write the total as `*` when it does not know it, which yields
/// `None` and leaves the transfer unverified rather than wrongly rejected.
fn content_range_total(header: &str) -> Option<u64> {
    header.rsplit('/').next()?.trim().parse::<u64>().ok()
}

/// Total length of the finished file as the response describes it: the
/// `Content-Range` total for a 206, otherwise `Content-Length`.
fn expected_total_from_response(response: &reqwest::blocking::Response) -> Option<u64> {
    if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let header = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)?
            .to_str()
            .ok()?;
        return content_range_total(header);
    }
    response.content_length()
}

/// Downloads one flat population TIFF, continuing an interrupted transfer when
/// the partial on disk came from this same URL.
///
/// A mirror serving a multi-gigabyte raster slowly outlives any single request
/// ceiling, so each attempt has to keep the ground it gained: the transfer then
/// converges across retries and across restarts instead of returning to zero
/// every time the ceiling trips.
///
/// This depends on the host honouring `Range`. The Cloudflare mirror does.
/// `data.worldpop.org` advertises `Accept-Ranges: bytes` and then ignores the
/// header, which [`PopulationDownloadError::NotResumable`] reports so retries
/// against that source stop rather than restarting from zero; the next source
/// in the fallback chain is tried instead.
fn download_raw_population_tile(
    client: &reqwest::blocking::Client,
    url: &str,
    temporary_path: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    let resume_from = resumable_partial_bytes(temporary_path, url);

    // An attempt that streamed the whole file but died before the rename has
    // nothing left to fetch; asking for a range past the end would only earn a
    // 416 and throw the completed bytes away.
    if resume_from > 0
        && let Some((_, Some(total))) = read_partial_source(temporary_path)
        && resume_from == total
    {
        return Ok(());
    }

    let mut request = client.get(url);
    if resume_from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let response = request.send().map_err(|error| {
        PopulationDownloadError::Failed(format!("HTTP request failed: {error}"))
    })?;

    // The partial is out of step with what the server will serve -- it has been
    // replaced, or truncated on the host. Start over rather than splice.
    if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        discard_partial(temporary_path);
        return Err(PopulationDownloadError::Failed(
            "server rejected the resume range; the partial download was discarded".to_string(),
        ));
    }
    if !response.status().is_success() {
        return Err(PopulationDownloadError::Failed(format!(
            "server returned {}",
            response.status()
        )));
    }

    // A host that ignores `Range` answers 200 with the whole body, so the
    // partial has to be overwritten rather than appended to.
    let append = resume_from > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let server_ignored_range = resume_from > 0 && !append;
    let expected_total = expected_total_from_response(&response);
    write_partial_source(temporary_path, url, expected_total);

    let mut outcome = stream_population_response_into(response, temporary_path, transfer, append);

    // A truncated body reads as a clean end of stream, so without this the
    // caller would rename a partial raster into the cache as a finished one.
    let on_disk = partial_bytes_on_disk(temporary_path);
    if outcome.is_ok()
        && let Some(total) = expected_total
        && on_disk < total
    {
        outcome = Err(PopulationDownloadError::Failed(format!(
            "connection ended after {on_disk} of {total} bytes"
        )));
    }

    match outcome {
        Err(PopulationDownloadError::Failed(detail)) if server_ignored_range => {
            Err(PopulationDownloadError::NotResumable(format!(
                "{detail}; this source ignores Range requests, so an interrupted transfer cannot be resumed"
            )))
        }
        other => other,
    }
}

/// Whether a 7-Zip entry name is one we are willing to write to disk.
///
/// An archive is free to name its entries `../../evil` — or, on Windows, an
/// absolute path, which `Path::join` substitutes for the destination
/// wholesale. Either one puts attacker-chosen bytes anywhere the process can
/// write, which on Windows includes the per-user Startup folder. The
/// population mirror this archive comes from is user-configurable and its
/// bytes are not signed, so the archive is untrusted input rather than an
/// implementation detail of our own packer.
///
/// `sevenz_rust2` contains its own entry names (this is the RUSTSEC-2026-0245
/// hole that went unfixed in the abandoned `sevenz-rust`), so this check is
/// defense in depth rather than the only thing standing between a hostile
/// archive and the filesystem. It is kept because it judges the name alone: it
/// never touches the filesystem, so there is no window between the check and
/// the write, and it needs no `canonicalize` on a directory tree the archive is
/// still being unpacked into.
fn entry_name_is_contained(name: &str) -> bool {
    use std::path::Component;

    let mut names_something = false;
    for component in Path::new(name).components() {
        match component {
            Component::Normal(_) => names_something = true,
            // `./raster.tif` is how some packers spell a plain relative name.
            // A current-directory hop cannot move the write, so refusing it
            // would fail an honest archive for nothing.
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }

    // An entry that resolves to no name at all (`""`, `.`) addresses the
    // destination directory itself rather than a file inside it.
    names_something
}

/// Extracts a downloaded release archive, refusing any entry that would land
/// outside `extract_dir`.
///
/// See [`entry_name_is_contained`] for why the entry names cannot be trusted.
fn extract_population_archive(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    sevenz_rust2::decompress_file_with_extract_fn(
        archive_path,
        extract_dir,
        |entry, reader, dest| {
            if !entry_name_is_contained(entry.name()) {
                return Err(sevenz_rust2::Error::Io(
                    std::io::Error::other(format!(
                        "archive entry {:?} would be written outside the extraction directory",
                        entry.name()
                    )),
                    "entry_name_is_contained".into(),
                ));
            }
            sevenz_rust2::default_entry_extract_fn(entry, reader, dest)
        },
    )
    .map_err(|error| error.to_string())
}

/// Locates the raster inside an extracted release archive.
///
/// Require the exact constrained filename. Accepting an arbitrary TIFF would
/// allow an old unconstrained archive to be cached as the new dataset.
fn locate_extracted_tiff(extract_dir: &Path, expected: &std::ffi::OsStr) -> Option<PathBuf> {
    let exact = extract_dir.join(expected);
    if exact.is_file() {
        return Some(exact);
    }

    None
}

/// Cap on total bytes downloaded across all parts of one GitHub release archive.
const MAX_POPULATION_ARCHIVE_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Ceiling on a single population request, sized to catch a hung connection
/// rather than to bound the transfer. See the client builder for why.
const POPULATION_REQUEST_CEILING: std::time::Duration = std::time::Duration::from_secs(1800);

/// How many times one source may be resumed while it keeps making progress.
const POPULATION_RESUME_ATTEMPTS: u32 = 12;

/// Downloads a multipart `.7z.NNN` release archive (parts 001.. until the first 404), joins the
/// parts, extracts it, and moves the expected TIFF to `destination`. Parts are not resumed; a
/// failure restarts the archive. Blocking network and disk work: worker threads only. The scratch
/// directory beside `destination` is always removed.
fn download_github_archive_tile(
    client: &reqwest::blocking::Client,
    base_url: &str,
    iso3_lower: &str,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    let archive_stem = github_archive_stem(iso3_lower);
    let work_dir = destination.with_file_name(format!(".{}.github", transfer.tile_id));
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|error| {
        PopulationDownloadError::Failed(format!("failed to create archive workspace: {error}"))
    })?;

    let result = (|| {
        let mut part_paths = Vec::new();

        for part in 1..=999 {
            let url = build_github_archive_part_url(base_url, iso3_lower, part);
            crate::engine::download_tracker::set_download_uri(transfer.tile_id, url.clone());
            let response = client.get(&url).send().map_err(|error| {
                PopulationDownloadError::Failed(format!("HTTP request failed for {url}: {error}"))
            })?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                if part == 1 {
                    return Err(PopulationDownloadError::Failed(
                        "release archive is not available".to_string(),
                    ));
                }
                break;
            }
            if !response.status().is_success() {
                return Err(PopulationDownloadError::Failed(format!(
                    "server returned {} for {url}",
                    response.status()
                )));
            }

            let part_path = work_dir.join(format!("{archive_stem}.7z.{part:03}"));
            stream_population_response_to_file(response, &part_path, transfer)?;
            part_paths.push(part_path);

            if transfer.bytes > MAX_POPULATION_ARCHIVE_BYTES {
                return Err(PopulationDownloadError::Failed(
                    "downloaded archive exceeded maximum permitted size of 4 GiB".to_string(),
                ));
            }
        }

        let archive_path = work_dir.join(format!("{archive_stem}.7z"));
        let mut archive = std::fs::File::create(&archive_path).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to reassemble archive: {error}"))
        })?;
        for part_path in part_paths {
            let mut part_file = std::fs::File::open(part_path).map_err(|error| {
                PopulationDownloadError::Failed(format!("failed to read archive part: {error}"))
            })?;
            std::io::copy(&mut part_file, &mut archive).map_err(|error| {
                PopulationDownloadError::Failed(format!("failed to reassemble archive: {error}"))
            })?;
        }

        let extract_dir = work_dir.join("extracted");
        extract_population_archive(&archive_path, &extract_dir).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to extract GitHub archive: {error}"))
        })?;
        let file_name = destination.file_name().ok_or_else(|| {
            PopulationDownloadError::Failed(
                "population cache destination has no filename".to_string(),
            )
        })?;
        let extracted_tile = locate_extracted_tiff(&extract_dir, file_name).ok_or_else(|| {
            PopulationDownloadError::Failed(
                "GitHub archive did not contain the expected TIFF".to_string(),
            )
        })?;
        let _mutation = crate::engine::disk_cache::mutation_guard(destination);
        if std::fs::remove_file(destination).is_ok() {
            crate::engine::disk_cache::note_file_removed(destination);
        }
        std::fs::rename(&extracted_tile, destination).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to cache extracted TIFF: {error}"))
        })?;
        let bytes = std::fs::metadata(destination)
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        crate::engine::disk_cache::note_file_written(destination, bytes);

        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&work_dir);
    result
}

use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;

/// A partially-decoded population raster for one country.
pub struct PopulationTile {
    pub id: String,
    pub iso3: String,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
    pub width: u32,
    pub height: u32,

    // The raster is stored in TIFF chunks (strips or tiles) of this size; `chunks_across` is
    // chunks per row. Chunk index = chunk_y * chunks_across + chunk_x.
    chunk_width: u32,
    chunk_height: u32,
    chunks_across: u32,

    // Two locks rather than one: every query reads the cache, but only a miss
    // needs the decoder. Sharing a lock made a warm hit wait behind another
    // worker's file read and decode, which serialized the whole rayon pool on
    // the per-candidate queries the site finder issues.
    decoder: std::sync::Mutex<tiff::decoder::Decoder<std::fs::File>>,
    cache: std::sync::Mutex<LruCache<u32, Arc<Vec<f32>>>>,
}

impl PopulationTile {
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }

    /// Worker-only sample from an already loaded raster. NoData, failed chunk
    /// decoding and coordinates outside its extent remain unavailable, while a
    /// genuine zero-population pixel returns Some(0). The value is people per km², from the
    /// pixel count and the pixel's approximate ground area (111,320 m per degree, with the
    /// longitude scale floored at cos 0.01 near the poles).
    pub fn population_density_at_point(&self, lat: f64, lon: f64) -> Option<f64> {
        if !lat.is_finite()
            || !lon.is_finite()
            || !self.contains(lat, lon)
            || self.width == 0
            || self.height == 0
        {
            return None;
        }
        let col = (((lon - self.min_lon) / (self.max_lon - self.min_lon) * f64::from(self.width))
            .floor() as u32)
            .min(self.width - 1);
        let row = (((self.max_lat - lat) / (self.max_lat - self.min_lat) * f64::from(self.height))
            .floor() as u32)
            .min(self.height - 1);
        let chunk_x = col / self.chunk_width;
        let chunk_y = row / self.chunk_height;
        let width = self
            .chunk_width
            .min(self.width - chunk_x * self.chunk_width);
        let index = ((row % self.chunk_height) * width + col % self.chunk_width) as usize;
        let chunk = self.chunk_data(chunk_y * self.chunks_across + chunk_x)?;
        let value = f64::from(*chunk.get(index)?);
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let area_km2 = (self.max_lat - self.min_lat) / f64::from(self.height)
            * 111_320.0
            * (self.max_lon - self.min_lon)
            / f64::from(self.width)
            * 111_320.0
            * lat.to_radians().cos().abs().max(0.01)
            / 1e6;
        (area_km2.is_finite() && area_km2 > 0.0).then_some(value / area_km2)
    }

    /// Returns one decoded chunk, reading the file only on a cache miss.
    ///
    /// Neither lock is ever held across the other's work except for the
    /// re-check that stops two workers decoding the same chunk. A read failure
    /// is deliberately not cached: caching it as an empty chunk would make
    /// every later query for it read as a silent zero instead of retrying.
    fn chunk_data(&self, chunk_index: u32) -> Option<Arc<Vec<f32>>> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&chunk_index)
        {
            return Some(cached.clone());
        }

        use tiff::decoder::DecodingResult;
        let mut decoder = self.decoder.lock().unwrap_or_else(|e| e.into_inner());
        // Double-checked locking: re-check the cache after acquiring decoder lock to avoid
        // redundant decoding if another thread populated the chunk while waiting.
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&chunk_index)
        {
            return Some(cached.clone());
        }
        let data = match decoder.read_chunk(chunk_index) {
            Ok(DecodingResult::F32(v)) => v,
            Ok(DecodingResult::F16(v)) => v.into_iter().map(|x| x.to_f32()).collect(),
            Ok(DecodingResult::F64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U8(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U16(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U32(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::U64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I8(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I16(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I32(v)) => v.into_iter().map(|x| x as f32).collect(),
            Ok(DecodingResult::I64(v)) => v.into_iter().map(|x| x as f32).collect(),
            Err(e) => {
                eprintln!("[Population] Failed to read chunk {}: {}", chunk_index, e);
                return None;
            }
        };
        drop(decoder);

        let data = Arc::new(data);
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(chunk_index, data.clone());
        Some(data)
    }

    /// Calculate the sum of populations across all given hex-cell centers without resolution scaling.
    pub fn sum_centers(&self, centers: &[(f64, f64)]) -> f64 {
        self.sum_centers_scaled(centers, None)
    }

    /// Calculate the sum of populations across all given hex-cell centers.
    ///
    /// Centers are grouped by chunk so each chunk is decoded once. Centers outside the raster,
    /// NoData pixels and chunks that fail to read contribute nothing (no error is reported).
    ///
    /// When `hex_resolution_m` is provided, each sampled pixel is scaled by the
    /// ratio of the global map hex's ground area to the raster pixel area at that latitude,
    /// providing an accurate, resolution-invariant population estimate.
    pub fn sum_centers_scaled(&self, centers: &[(f64, f64)], hex_resolution_m: Option<f64>) -> f64 {
        let mut chunk_requests: HashMap<u32, Vec<(usize, f64)>> = HashMap::new();

        for &(lat, lon) in centers {
            let Some((chunk_index, local_idx)) = self.chunk_slot(lat, lon) else {
                continue;
            };

            let scale = if let Some(res) = hex_resolution_m {
                let pixel_area_m2 = self.pixel_area_m2(lat);
                // The global grid uses a fixed longitude scale at 45 degrees.
                // Its cells' ground area changes with latitude, just as the
                // raster pixels' area does; using nominal hex area biases totals.
                // 2.598... = 3*sqrt(3)/2, the area of a regular hexagon of unit side
                // (`res` is the hex side length).
                let hex_area_m2 = 2.598076211353316
                    * res.powi(2)
                    * crate::engine::site_finder::hex_ground_x_scale(lat);
                (hex_area_m2 / pixel_area_m2.max(1.0)).max(0.0)
            } else {
                1.0
            };

            chunk_requests
                .entry(chunk_index)
                .or_default()
                .push((local_idx, scale));
        }

        self.sum_chunk_requests(chunk_requests)
    }

    /// Fills unsampled centers from this raster, decoding each requested chunk once.
    fn sample_hex_populations(
        &self,
        centers: &[(f64, f64)],
        hex_area_m2: f64,
        populations: &mut [Option<f64>],
    ) {
        let mut requests = HashMap::<u32, Vec<(usize, usize)>>::new();
        for (index, &(lat, lon)) in centers.iter().enumerate() {
            if populations[index].is_none()
                && let Some((chunk, local)) = self.chunk_slot(lat, lon)
            {
                requests.entry(chunk).or_default().push((index, local));
            }
        }
        for (chunk, indices) in requests {
            let Some(data) = self.chunk_data(chunk) else {
                continue;
            };
            for (index, local) in indices {
                let Some(&count) = data.get(local) else {
                    continue;
                };
                if count.is_finite() && count >= 0.0 {
                    let lat = centers[index].0;
                    let area = hex_area_m2 * crate::engine::site_finder::hex_ground_x_scale(lat);
                    populations[index] =
                        Some(f64::from(count) * area / self.pixel_area_m2(lat).max(1.0));
                }
            }
        }
    }

    /// Calculate the sum of populations across area-weighted geographic samples.
    ///
    /// Each sample is `(lat, lon, sample_area_m2)`. The sampled pixel value is
    /// converted to population density and multiplied by `sample_area_m2`.
    pub fn sum_area_weighted_samples(&self, samples: &[(f64, f64, f64)]) -> f64 {
        let mut chunk_requests: HashMap<u32, Vec<(usize, f64)>> = HashMap::new();

        for &(lat, lon, sample_area_m2) in samples {
            let Some((chunk_index, local_idx)) = self.chunk_slot(lat, lon) else {
                continue;
            };
            let scale = (sample_area_m2 / self.pixel_area_m2(lat).max(1.0)).max(0.0);
            chunk_requests
                .entry(chunk_index)
                .or_default()
                .push((local_idx, scale));
        }

        self.sum_chunk_requests(chunk_requests)
    }

    /// Ground area of one raster pixel at `lat`, in square meters.
    fn pixel_area_m2(&self, lat: f64) -> f64 {
        let deg_lat_step = (self.max_lat - self.min_lat) / self.height as f64;
        let deg_lon_step = (self.max_lon - self.min_lon) / self.width as f64;
        let pixel_h_m = deg_lat_step * 111_320.0;
        let pixel_w_m = deg_lon_step * 111_320.0 * lat.to_radians().cos().abs().max(0.01);
        pixel_h_m * pixel_w_m
    }

    /// The chunk and in-chunk index of the pixel holding `(lat, lon)`, or `None`
    /// outside the raster.
    fn chunk_slot(&self, lat: f64, lon: f64) -> Option<(u32, usize)> {
        if !self.contains(lat, lon) {
            return None;
        }

        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat);

        let col = (x_pct * self.width as f64).floor() as u32;
        let row = (y_pct * self.height as f64).floor() as u32;

        let safe_col = col.min(self.width.saturating_sub(1));
        let safe_row = row.min(self.height.saturating_sub(1));

        let chunk_x = safe_col / self.chunk_width;
        let chunk_y = safe_row / self.chunk_height;
        let chunk_index = chunk_y * self.chunks_across + chunk_x;

        let local_col = safe_col % self.chunk_width;
        let local_row = safe_row % self.chunk_height;
        let data_width = self
            .chunk_width
            .min(self.width - chunk_x * self.chunk_width);
        let local_idx = (local_row * data_width + local_col) as usize;
        Some((chunk_index, local_idx))
    }

    /// Sums `value * scale` over grouped `(local index, scale)` requests, decoding
    /// each chunk once. NoData pixels and unreadable chunks contribute nothing.
    fn sum_chunk_requests(&self, chunk_requests: HashMap<u32, Vec<(usize, f64)>>) -> f64 {
        let mut total: f64 = 0.0;
        for (chunk_index, local_requests) in chunk_requests {
            let Some(chunk_data) = self.chunk_data(chunk_index) else {
                continue;
            };

            for (local_idx, scale) in local_requests {
                if local_idx < chunk_data.len() {
                    let value = chunk_data[local_idx];
                    if value.is_finite() && value >= 0.0 {
                        total += (value as f64) * scale;
                    }
                }
            }
        }
        total
    }

    /// Calculate population density in people per km² within a circular radius around a (lat, lon) point.
    ///
    /// Reads and sums all pixels whose centers fall within `radius_m`, then
    /// divides by the area those pixels actually cover — not by the area of the
    /// whole circle. The two differ whenever the circle runs off the raster or
    /// over NoData, which is the normal case at a border or a coast, and
    /// dividing by the full circle there would report a quiet site that is not
    /// quiet. `None` means no pixel carried a usable value, which is a
    /// different answer from a measured zero.
    ///
    /// Uses chunk caching so repeated queries in the same region do not re-read TIFF data.
    pub fn population_density_in_circle(&self, lat: f64, lon: f64, radius_m: f64) -> Option<f64> {
        if !self.contains(lat, lon) || radius_m <= 0.0 {
            return None;
        }

        let m_per_deg_lat = 111_320.0;
        let m_per_deg_lon = 111_320.0 * lat.to_radians().cos().abs().max(0.01);

        let d_lat = radius_m / m_per_deg_lat;
        let d_lon = radius_m / m_per_deg_lon;

        let min_lat_query = (lat - d_lat).max(self.min_lat);
        let max_lat_query = (lat + d_lat).min(self.max_lat);
        let min_lon_query = (lon - d_lon).max(self.min_lon);
        let max_lon_query = (lon + d_lon).min(self.max_lon);

        if min_lat_query > max_lat_query || min_lon_query > max_lon_query {
            return None;
        }

        let x_pct_min = (min_lon_query - self.min_lon) / (self.max_lon - self.min_lon);
        let x_pct_max = (max_lon_query - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct_min = (self.max_lat - max_lat_query) / (self.max_lat - self.min_lat);
        let y_pct_max = (self.max_lat - min_lat_query) / (self.max_lat - self.min_lat);

        let col_start =
            ((x_pct_min * self.width as f64).floor() as i64).clamp(0, self.width as i64 - 1) as u32;
        let col_end =
            ((x_pct_max * self.width as f64).ceil() as i64).clamp(0, self.width as i64 - 1) as u32;
        let row_start = ((y_pct_min * self.height as f64).floor() as i64)
            .clamp(0, self.height as i64 - 1) as u32;
        let row_end = ((y_pct_max * self.height as f64).ceil() as i64)
            .clamp(0, self.height as i64 - 1) as u32;

        let r2 = radius_m * radius_m;
        let mut chunk_requests: HashMap<u32, Vec<usize>> = HashMap::new();

        for row in row_start..=row_end {
            let p_lat = self.max_lat
                - (row as f64 + 0.5) / self.height as f64 * (self.max_lat - self.min_lat);
            let d_north = (p_lat - lat) * m_per_deg_lat;
            let d_north2 = d_north * d_north;
            if d_north2 > r2 {
                continue;
            }

            let chunk_y = row / self.chunk_height;
            let local_row = row % self.chunk_height;

            for col in col_start..=col_end {
                let p_lon = self.min_lon
                    + (col as f64 + 0.5) / self.width as f64 * (self.max_lon - self.min_lon);
                let d_east = (p_lon - lon) * m_per_deg_lon;
                if d_north2 + d_east * d_east <= r2 {
                    let chunk_x = col / self.chunk_width;
                    let chunk_index = chunk_y * self.chunks_across + chunk_x;
                    let local_col = col % self.chunk_width;
                    let data_width = self
                        .chunk_width
                        .min(self.width - chunk_x * self.chunk_width);
                    let local_idx = (local_row * data_width + local_col) as usize;

                    chunk_requests
                        .entry(chunk_index)
                        .or_default()
                        .push(local_idx);
                }
            }
        }

        if chunk_requests.is_empty() {
            return None;
        }

        let mut total_pop: f64 = 0.0;
        let mut sampled_pixels: u64 = 0;

        for (chunk_index, local_idxs) in chunk_requests {
            let Some(chunk_data) = self.chunk_data(chunk_index) else {
                continue;
            };

            for local_idx in local_idxs {
                if local_idx < chunk_data.len() {
                    let value = chunk_data[local_idx];
                    if value.is_finite() && value >= 0.0 {
                        total_pop += value as f64;
                        sampled_pixels += 1;
                    }
                }
            }
        }

        if sampled_pixels == 0 {
            return None;
        }

        let pixel_width_m = (self.max_lon - self.min_lon) / self.width as f64 * m_per_deg_lon;
        let pixel_height_m = (self.max_lat - self.min_lat) / self.height as f64 * m_per_deg_lat;
        let sampled_area_km2 = sampled_pixels as f64 * pixel_width_m * pixel_height_m / 1.0e6;
        if sampled_area_km2 <= 0.0 {
            return None;
        }

        Some((total_pop / sampled_area_km2).max(0.0))
    }
}

/// Configured sources plus the list actually used for downloads. `RIDGECAST_WORLDPOP_MIRROR`
/// replaces the download list with a single mirror. `identity` digests the download list and
/// scopes loaded tiles and failure markers, so changing sources never reuses stale state.
#[derive(Clone)]
struct PopulationSourceSnapshot {
    sources: Vec<PopulationSource>,
    download_sources: Vec<PopulationSource>,
    identity: [u8; 32],
}

impl PopulationSourceSnapshot {
    fn new(sources: Vec<PopulationSource>) -> Self {
        let sources: Vec<_> = sources
            .into_iter()
            .map(PopulationSource::migrate_legacy_worldpop)
            .collect();
        let download_sources = if let Ok(base_url) = std::env::var("RIDGECAST_WORLDPOP_MIRROR") {
            vec![PopulationSource::new(
                "RIDGECAST_WORLDPOP_MIRROR",
                base_url,
                PopulationSourceLayout::WorldPopDirectory,
                false,
            )]
        } else {
            sources.clone()
        };
        let identity = crate::engine::coverage_cache::stable_digest(&download_sources);
        Self {
            sources,
            download_sources,
            identity,
        }
    }
}

struct PopulationTileEntry {
    source_identity: [u8; 32],
    tile: Arc<PopulationTile>,
}

impl std::ops::Deref for PopulationTileEntry {
    type Target = PopulationTile;
    fn deref(&self) -> &Self::Target {
        &self.tile
    }
}

/// Tiles whose download or decode failed, keyed by (source identity, tile id), so they are not
/// retried until `clear_failed`.
type FailedPopulationTiles = Arc<RwLock<HashSet<([u8; 32], String)>>>;

/// Manages downloading, caching, and querying of WorldPop population rasters.
///
/// Query methods use only tiles already in memory and never download; `fetch_tile_for_country`
/// downloads and must run on a worker. `data_revision` increases whenever the loaded set or
/// sources change, so dependents can invalidate cached results.
pub struct PopulationManager {
    cache_dir: PathBuf,
    sources: RwLock<PopulationSourceSnapshot>,
    tiles: Arc<RwLock<Vec<PopulationTileEntry>>>,
    data_revision: Arc<AtomicUsize>,
    in_flight_downloads: Arc<std::sync::Mutex<HashSet<String>>>,
    failed_tiles: FailedPopulationTiles,
}

impl PopulationManager {
    pub fn new(cache_dir_override: Option<PathBuf>) -> Self {
        Self::with_sources(cache_dir_override, default_population_sources())
    }

    pub fn with_sources(
        cache_dir_override: Option<PathBuf>,
        sources: Vec<PopulationSource>,
    ) -> Self {
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("population")
        });
        std::fs::create_dir_all(&cache_dir).unwrap_or_default();

        Self {
            cache_dir,
            sources: RwLock::new(PopulationSourceSnapshot::new(sources)),
            tiles: Arc::new(RwLock::new(Vec::new())),
            data_revision: Arc::new(AtomicUsize::new(0)),
            in_flight_downloads: Arc::new(std::sync::Mutex::new(HashSet::new())),
            failed_tiles: Arc::new(RwLock::new(HashSet::new())),
        }
    }

    pub fn sources(&self) -> Vec<PopulationSource> {
        self.sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .sources
            .clone()
    }

    pub(crate) fn source_identity(&self) -> [u8; 32] {
        self.sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity
    }

    /// Freeze sources while sharing the managed catalog under its immutable source identity.
    pub(crate) fn fork_for_site_scan(&self) -> Self {
        Self {
            cache_dir: self.cache_dir.clone(),
            sources: RwLock::new(
                self.sources
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            tiles: self.tiles.clone(),
            data_revision: self.data_revision.clone(),
            in_flight_downloads: self.in_flight_downloads.clone(),
            failed_tiles: self.failed_tiles.clone(),
        }
    }

    pub fn update_sources(&self, sources: Vec<PopulationSource>) {
        *self.sources.write().unwrap_or_else(|e| e.into_inner()) =
            PopulationSourceSnapshot::new(sources);
        self.data_revision.fetch_add(1, Ordering::Release);
    }

    fn loaded_tiles_for_source(&self, identity: [u8; 32]) -> Vec<Arc<PopulationTile>> {
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|entry| entry.source_identity == identity)
            .map(|entry| entry.tile.clone())
            .collect()
    }

    pub(crate) fn loaded_tiles(&self) -> Vec<Arc<PopulationTile>> {
        self.loaded_tiles_for_source(
            self.sources
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .identity,
        )
    }

    /// Takes the first usable sample at each center, including zero, from the supplied raster snapshot.
    pub(crate) fn coverage_hex_populations(
        tiles: &[Arc<PopulationTile>],
        centers: &[(f64, f64)],
        hex_resolution_m: f64,
    ) -> Vec<Option<f64>> {
        let mut populations = vec![None; centers.len()];
        let area = 2.598076211353316 * hex_resolution_m.powi(2);
        for tile in tiles {
            tile.sample_hex_populations(centers, area, &mut populations);
        }
        populations
    }

    pub fn data_revision(&self) -> usize {
        self.data_revision.load(Ordering::Acquire)
    }

    /// True while a population raster is being downloaded or decoded.
    pub fn is_loading_data(&self) -> bool {
        !self
            .in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// True once at least one population raster is ready for point queries.
    pub fn has_loaded_data(&self) -> bool {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|entry| entry.source_identity == identity)
    }

    /// Metadata only: never decodes raster pixels or starts I/O on the UI thread.
    pub fn loaded_raster_bounds(&self) -> Vec<(String, RasterBounds)> {
        self.loaded_tiles()
            .iter()
            .map(|tile| {
                (
                    tile.iso3.clone(),
                    RasterBounds {
                        west: tile.min_lon,
                        south: tile.min_lat,
                        east: tile.max_lon,
                        north: tile.max_lat,
                    },
                )
            })
            .collect()
    }

    /// Worker-only synchronous disk restore for explicit task readiness; never downloads.
    /// Returns whether the country's tile is loaded afterwards.
    pub fn load_cached_country(&self, iso3: &str) -> bool {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        let country = iso3.to_ascii_lowercase();
        let id = format!("worldpop_{country}_2020_UNadj_constrained");
        if self
            .loaded_tiles_for_source(identity)
            .iter()
            .any(|t| t.id == id)
        {
            return true;
        }
        let path = self
            .cache_dir
            .join(format!("{country}_ppp_2020_UNadj_constrained.tif"));
        let Some(tile) = Self::load_tile_from_disk(&path, &iso3.to_ascii_uppercase(), &id) else {
            return false;
        };
        if let Ok(mut tiles) = self.tiles.write() {
            if !tiles
                .iter()
                .any(|t| t.source_identity == identity && t.id == id)
            {
                tiles.push(PopulationTileEntry {
                    source_identity: identity,
                    tile: Arc::new(tile),
                });
                self.data_revision.fetch_add(1, Ordering::Release);
            }
            true
        } else {
            false
        }
    }
    /// Preload any previously-downloaded population rasters from the cache directory.
    /// Spawns a rayon task and returns immediately; never downloads.
    pub fn preload_cached_tiles(self: &Arc<Self>) {
        let mgr = Arc::new(self.fork_for_site_scan());
        let identity = mgr
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        rayon::spawn(move || {
            if let Ok(entries) = std::fs::read_dir(&mgr.cache_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("tif") {
                        let file_stem = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if !file_stem.ends_with("_ppp_2020_UNadj_constrained") {
                            continue;
                        }
                        let iso3 = file_stem
                            .strip_suffix("_ppp_2020_UNadj_constrained")
                            .unwrap_or(&file_stem)
                            .to_ascii_uppercase();
                        let tile_id = format!(
                            "worldpop_{}_2020_UNadj_constrained",
                            iso3.to_ascii_lowercase()
                        );

                        {
                            let tiles = mgr.loaded_tiles_for_source(identity);
                            if tiles.iter().any(|t| t.id == tile_id) {
                                continue;
                            }
                        }

                        if let Some(tile) = Self::load_tile_from_disk(&path, &iso3, &tile_id) {
                            eprintln!("[Population] Background loaded {} into memory.", tile.id);
                            let mut tiles = mgr.tiles.write().unwrap_or_else(|e| e.into_inner());
                            if !tiles
                                .iter()
                                .any(|t| t.source_identity == identity && t.id == tile.id)
                            {
                                tiles.push(PopulationTileEntry {
                                    source_identity: identity,
                                    tile: Arc::new(tile),
                                });
                                mgr.data_revision.fetch_add(1, Ordering::Release);
                            }
                        }
                    }
                }
            }
        });
    }

    /// Returns a tile already decoded in memory without touching disk or
    /// starting a download. Safe for the UI thread.
    pub fn loaded_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<PopulationTile>> {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|entry| entry.source_identity == identity && entry.tile.contains(lat, lon))
            .map(|entry| entry.tile.clone())
    }

    /// Worker-only cached sampling without downloads. An overlapping NoData
    /// country rectangle must not hide a valid sample from another raster.
    pub fn population_density_at_point(&self, lat: f64, lon: f64) -> Option<f64> {
        let tiles = self.loaded_tiles();
        tiles
            .iter()
            .find_map(|tile| tile.population_density_at_point(lat, lon))
    }

    /// Calculate population density in people per km² within a circle around (lat, lon)
    /// if a cached or loaded tile covers the point. Returns `None` if no tile is loaded.
    pub fn population_density_in_circle(&self, lat: f64, lon: f64, radius_m: f64) -> Option<f64> {
        // Countries crossing the antimeridian can have nearly global COG
        // rectangles. NoData in one such raster must not hide another country.
        // Release the metadata lock before chunk reads so preloading can publish
        // tiles without making UI metadata queries wait behind file decoding.
        let tiles = self.loaded_tiles();
        tiles
            .iter()
            .filter(|tile| tile.contains(lat, lon))
            .find_map(|tile| tile.population_density_in_circle(lat, lon, radius_m))
    }

    /// Sum the population across all hex-cell centers, defaulting to 50 m hex resolution.
    pub fn sum_population_from_centers(&self, centers: &[(f64, f64)]) -> f64 {
        self.sum_population_from_centers_with_resolution(centers, 50.0)
    }

    /// Sum the population across all hex-cell centers, scaling each cell by the ratio
    /// of the hex area to the raster pixel area so estimates remain invariant to hex resolution.
    pub fn sum_population_from_centers_with_resolution(
        &self,
        centers: &[(f64, f64)],
        hex_resolution_m: f64,
    ) -> f64 {
        let tiles = self.loaded_tiles();
        let mut total: f64 = 0.0;
        for tile in tiles.iter() {
            total += tile.sum_centers_scaled(centers, Some(hex_resolution_m));
        }
        total
    }

    /// Sum the population across area-weighted geographic samples (such as ray propagation points).
    pub fn sum_population_from_area_weighted_samples(&self, samples: &[(f64, f64, f64)]) -> f64 {
        let tiles = self.loaded_tiles();
        let mut total: f64 = 0.0;
        for tile in tiles.iter() {
            total += tile.sum_area_weighted_samples(samples);
        }
        total
    }

    /// Fetch (download if needed) the population tile for the ISO3 country code. Returns the
    /// tile if successful.
    ///
    /// Blocking network and disk work: worker threads only. Concurrent callers for the same
    /// country wait for the one download in flight (the UI thread instead gets `None`
    /// immediately). A failure is remembered until `clear_failed`; a canceled download keeps its
    /// partial file so it resumes next time.
    pub fn fetch_tile_for_country(&self, iso3: &str) -> Option<Arc<PopulationTile>> {
        let source_snapshot = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let identity = source_snapshot.identity;
        let iso3_upper = iso3.to_ascii_uppercase();
        let iso3_lower = iso3.to_ascii_lowercase();
        let tile_id = format!("worldpop_{}_2020_UNadj_constrained", iso3_lower);
        let filename = format!("{}_ppp_2020_UNadj_constrained.tif", iso3_lower);

        // 1. Already loaded?
        {
            let tiles = self.loaded_tiles_for_source(identity);
            if let Some(tile) = tiles.iter().find(|t| t.id == tile_id) {
                return Some(tile.clone());
            }
        }

        // 2. Previously failed?
        if self
            .failed_tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(identity, tile_id.clone()))
        {
            return None;
        }

        // 3. Deduplicate in-flight downloads
        let is_main = crate::engine::terrain::is_main_thread();
        loop {
            {
                let tiles = self.loaded_tiles_for_source(identity);
                if let Some(tile) = tiles.iter().find(|t| t.id == tile_id) {
                    return Some(tile.clone());
                }
            }
            if self
                .failed_tiles
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&(identity, tile_id.clone()))
            {
                return None;
            }

            let mut in_flight = self
                .in_flight_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if in_flight.contains(&tile_id) {
                if is_main {
                    return None;
                }
                drop(in_flight);
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            in_flight.insert(tile_id.clone());
            break;
        }

        let result = (|| -> Option<Arc<PopulationTile>> {
            let path = self.cache_dir.join(&filename);

            if !path.exists() {
                eprintln!(
                    "[Population] Fetching WorldPop 2020 raster for {}...",
                    iso3_upper
                );

                // A wedged socket and a slow one need different bounds.
                // `connect_timeout` drops a mirror that is not answering in
                // seconds, while the ceiling on the transfer itself has to
                // tolerate a multi-gigabyte raster from a slow upstream --
                // WorldPop serves these at tens of KB/s. That ceiling is a
                // guard against a hung connection, not a deadline the download
                // is expected to meet: whatever it interrupts is resumed by the
                // next attempt.
                let client = reqwest::blocking::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(30))
                    .timeout(POPULATION_REQUEST_CEILING)
                    .build()
                    .ok()?;

                let download_ticket = crate::engine::download_tracker::begin_download()?;
                if !crate::engine::download_tracker::checkpoint(download_ticket) {
                    return None;
                }

                // WorldPop files cover the whole country; approximate bounds
                // as global for tracking purposes.
                let bounds = RasterBounds {
                    west: -180.0,
                    south: -90.0,
                    east: 180.0,
                    north: 90.0,
                };
                let sources = source_snapshot.download_sources.clone();
                let initial_url = sources
                    .iter()
                    .find(|source| source_is_usable(source))
                    .map(|source| population_source_tiff_url(source, &iso3_upper, &iso3_lower));

                crate::engine::download_tracker::register_download(
                    tile_id.clone(),
                    "Population".to_string(),
                    bounds,
                    "100m".to_string(),
                    None,
                    initial_url,
                );
                let tmp_path = self.cache_dir.join(format!("{}.tmp", filename));

                let mut transfer = PopulationTransfer {
                    tile_id: &tile_id,
                    ticket: download_ticket,
                    bytes: 0,
                };
                let mut cached = false;
                'sources: for source in sources.into_iter().filter(source_is_usable) {
                    let source_url = population_source_tiff_url(&source, &iso3_upper, &iso3_lower);
                    let source_name = source.label.as_str();
                    let use_multipart_archive = source.layout
                        == PopulationSourceLayout::GitHubRelease
                        && source.multipart_7z;
                    eprintln!("[Population] Trying {source_name}: {source_url}");
                    crate::engine::download_tracker::set_download_uri(&tile_id, source_url.clone());

                    // A source gets several attempts, but only while each one
                    // leaves more of the file on disk than it found. That keeps
                    // a slow upstream converging without letting a source that
                    // returns nothing spin: the first attempt that fails to
                    // advance the partial hands over to the next mirror.
                    for attempt in 1..=POPULATION_RESUME_ATTEMPTS {
                        let bytes_before = partial_bytes_on_disk(&tmp_path);
                        let result = if use_multipart_archive {
                            download_github_archive_tile(
                                &client,
                                &source.base_url,
                                &iso3_lower,
                                &path,
                                &mut transfer,
                            )
                        } else {
                            download_raw_population_tile(
                                &client,
                                &source_url,
                                &tmp_path,
                                &mut transfer,
                            )
                        };

                        match result {
                            Ok(()) => {
                                if use_multipart_archive {
                                    // The archive path wrote the cache file
                                    // directly, so a partial an earlier mirror
                                    // left behind is now dead weight -- and it
                                    // can be gigabytes of it.
                                    discard_partial(&tmp_path);
                                } else {
                                    let _mutation =
                                        crate::engine::disk_cache::mutation_guard(&path);
                                    if std::fs::remove_file(&path).is_ok() {
                                        crate::engine::disk_cache::note_file_removed(&path);
                                    }
                                    if std::fs::rename(&tmp_path, &path).is_err() {
                                        eprintln!("[Population] Failed to cache downloaded TIFF.");
                                        discard_partial(&tmp_path);
                                        break 'sources;
                                    }
                                    let bytes = std::fs::metadata(&path)
                                        .map(|metadata| metadata.len())
                                        .unwrap_or_default();
                                    crate::engine::disk_cache::note_file_written(&path, bytes);
                                    let _ = std::fs::remove_file(partial_source_path(&tmp_path));
                                }
                                cached = true;
                                break 'sources;
                            }
                            // The partial is deliberately left in place: a
                            // canceled multi-gigabyte transfer resumes rather
                            // than starting over when the user asks again.
                            Err(PopulationDownloadError::Canceled) => {
                                crate::engine::download_tracker::unregister_download(&tile_id);
                                return None;
                            }
                            Err(PopulationDownloadError::NotResumable(error)) => {
                                eprintln!("[Population] {source_name} unavailable: {error}");
                                break;
                            }
                            Err(PopulationDownloadError::Failed(error)) => {
                                eprintln!("[Population] {source_name} unavailable: {error}");
                                if use_multipart_archive {
                                    break;
                                }
                                let bytes_after = partial_bytes_on_disk(&tmp_path);
                                if bytes_after <= bytes_before {
                                    break;
                                }
                                eprintln!(
                                    "[Population] Resuming {source_name} from {:.1} MB (attempt {} of {}).",
                                    bytes_after as f64 / 1024.0 / 1024.0,
                                    attempt + 1,
                                    POPULATION_RESUME_ATTEMPTS
                                );
                            }
                        }
                    }

                    // The partial is left for the next mirror to discard rather
                    // than cleared here. `resumable_partial_bytes` refuses a
                    // partial whose sidecar names another URL, so correctness
                    // does not depend on clearing it -- and leaving it means
                    // the ground this source gained is still there when a later
                    // run reaches it again.
                }

                if !cached {
                    eprintln!("[Population] No population source could provide {iso3_upper}.");
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id,
                        format!("No enabled population source supplied {iso3_upper}."),
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((identity, tile_id.clone()));
                    return None;
                }

                crate::engine::download_tracker::unregister_download(&tile_id);
                let cached_bytes = std::fs::metadata(&path)
                    .map(|metadata| metadata.len() as usize)
                    .unwrap_or_default();
                eprintln!(
                    "[Population] Downloaded and cached {} ({:.1} MB).",
                    tile_id,
                    cached_bytes as f64 / 1024.0 / 1024.0
                );
            }

            // Decode from disk
            match Self::load_tile_from_disk(&path, &iso3_upper, &tile_id) {
                Some(tile) => Some(Arc::new(tile)),
                None => {
                    let _ = std::fs::remove_file(&path);
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((identity, tile_id.clone()));
                    None
                }
            }
        })();

        if let Some(ref tile) = result {
            let mut tiles = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if !tiles
                .iter()
                .any(|t| t.source_identity == identity && t.id == tile.id)
            {
                tiles.push(PopulationTileEntry {
                    source_identity: identity,
                    tile: tile.clone(),
                });
                self.data_revision.fetch_add(1, Ordering::Release);
            }
        }

        self.in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tile_id);
        result
    }

    /// Opens a WorldPop GeoTIFF as a `PopulationTile`. Reads only the header and georeference
    /// tags; pixel chunks are decoded lazily by queries. `None` (with a log line) for an
    /// unreadable file or missing/invalid georeferencing.
    fn load_tile_from_disk(
        path: &std::path::Path,
        iso3: &str,
        tile_id: &str,
    ) -> Option<PopulationTile> {
        use tiff::decoder::Decoder;

        crate::engine::disk_cache::touch(path);

        let file = std::fs::File::open(path).ok()?;
        let decoder = match Decoder::new(file) {
            Ok(d) => d,
            Err(e) => {
                eprintln!(
                    "[Population] TIFF header parse failed for {:?}: {}",
                    path.file_name().unwrap_or_default(),
                    e
                );
                return None;
            }
        };

        let mut limits = tiff::decoder::Limits::default();
        // WorldPop country rasters can be very large (USA ~900 MB decoded).
        limits.decoding_buffer_size = 4 * 1024 * 1024 * 1024;
        limits.intermediate_buffer_size = 4 * 1024 * 1024 * 1024;
        let mut decoder = decoder.with_limits(limits);

        let (width, height) = match decoder.dimensions() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[Population] Failed to read dimensions: {}", e);
                return None;
            }
        };

        // Read georeferencing from the TIFF tags.
        let scale = decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
            .ok();
        let tiepoint = decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
            .ok();

        let (min_lon, max_lat, max_lon, min_lat) =
            if let (Some(scale), Some(tie)) = (scale, tiepoint) {
                if scale.len() >= 2 && tie.len() >= 6 && scale[0] > 0.0 && scale[1] > 0.0 {
                    let west = tie[3] - tie[0] * scale[0];
                    let north = tie[4] + tie[1] * scale[1];
                    let east = west + scale[0] * width as f64;
                    let south = north - scale[1] * height as f64;
                    (west, north, east, south)
                } else {
                    eprintln!("[Population] Invalid georeference tags; skipping.");
                    return None;
                }
            } else {
                eprintln!("[Population] Missing georeference tags; skipping.");
                return None;
            };
        eprintln!(
            "[Population] Initializing tiled decoder for {} ({}x{}, {:.4}°–{:.4}°N, {:.4}°–{:.4}°E)...",
            tile_id, width, height, min_lat, max_lat, min_lon, max_lon
        );

        let (chunk_width, chunk_height) = decoder.chunk_dimensions();

        let chunks_across = width.div_ceil(chunk_width);

        Some(PopulationTile {
            id: tile_id.to_string(),
            iso3: iso3.to_ascii_uppercase(),
            min_lat,
            max_lat,
            min_lon,
            max_lon,
            width,
            height,
            chunk_width,
            chunk_height,
            chunks_across,
            decoder: std::sync::Mutex::new(decoder),
            // 32 decoded chunks stay in memory per tile.
            cache: std::sync::Mutex::new(LruCache::new(NonZeroUsize::new(32).unwrap())),
        })
    }

    /// Check if any tile covers this point (without downloading).
    pub fn has_data_for_point(&self, lat: f64, lon: f64) -> bool {
        self.loaded_tile_for_point(lat, lon).is_some()
    }

    /// Clear a failed-tile marker so the user can retry.
    pub fn clear_failed(&self, tile_id: &str) {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.failed_tiles
            .write()
            .unwrap()
            .remove(&(identity, tile_id.to_owned()));
    }
}

#[cfg(test)]
mod city_tests;

#[cfg(test)]
mod tests {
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
        let sampled = PopulationManager::coverage_hex_populations(
            &[tile.clone(), tile.clone()],
            &centers,
            50.0,
        );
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
                &[0.0f64, 0.0, 0.0, 0.0, 1.0, 0.0][..],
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
        let staging = Path::new(env!("CARGO_MANIFEST_DIR")).join("worldpop_tiles");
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
            assert!(
                matches!(chunk, tiff::decoder::DecodingResult::F32(values) if !values.is_empty())
            );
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
}
