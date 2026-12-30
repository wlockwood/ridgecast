use crate::engine::terrain::RasterBounds;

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

/// Validate a staged raster against the discovery footprint, allowing for
/// multiple extents. Countries outside this approximate catalog have no check.
pub(super) fn intersects_country(iso3: &str, tile: &super::PopulationTile) -> bool {
    let mut known = false;
    for def in COUNTRY_BOUNDS
        .iter()
        .filter(|d| d.iso3.eq_ignore_ascii_case(iso3))
    {
        known = true;
        if def.min_lon < tile.max_lon
            && def.max_lon > tile.min_lon
            && def.min_lat < tile.max_lat
            && def.max_lat > tile.min_lat
        {
            return true;
        }
    }
    !known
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
