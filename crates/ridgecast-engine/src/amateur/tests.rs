use super::address::{normalize_address, parse_full_address};
use super::import::{download_fcc_archive, import_directory, normalize_fcc_date};
use super::models::{AdvancedSearchQuery, HamBounds, HamFilter, SearchResult};
use super::nearby::{geocode_missing_nearby, prepare_nearby_zip_scope};
use super::query::{
    HAM_CLUSTER_THRESHOLD, query_markers, query_markers_cancellable, should_cluster_hams,
};
use super::schema::{initialize_database, open_connection};
use super::search::{search_advanced, search_advanced_with_geocoder};
use crate::engine::download_tracker::{TestOfflineScope, with_cached_downloads_only};
use rusqlite::params;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn coordinate_search_rejects_invalid_coordinates() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("amateur.sqlite");
    for latlon in [
        "NaN, -122.3",
        "47.6, inf",
        "91, -122.3",
        "47.6, 181",
        "47.6, -122.3, 900",
    ] {
        let query = AdvancedSearchQuery {
            latlon: latlon.into(),
            ..Default::default()
        };
        let error =
            search_advanced_with_geocoder(&database, &query, 50, |_| unreachable!()).unwrap_err();
        assert!(
            error.to_string().contains("decimal latitude"),
            "{latlon}: {error}"
        );
    }
    let query = AdvancedSearchQuery {
        latlon: "47.6, -122.3".into(),
        ..Default::default()
    };
    let results = search_advanced_with_geocoder(&database, &query, 50, |_| unreachable!()).unwrap();
    assert!(
        matches!(results.as_slice(), [SearchResult::Location(result)]
        if (result.lat, result.lon) == (47.6, -122.3))
    );
}

#[test]
fn offline_location_search_keeps_cached_matches_without_geocoding() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("amateur.sqlite");
    initialize_database(&database).unwrap();
    let conn = open_connection(&database).unwrap();
    conn.execute(
        "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('98101', 47.61, -122.33)",
        [],
    )
    .unwrap();
    let query = AdvancedSearchQuery {
        address: "123 Main St".to_string(),
        zip: "98101".to_string(),
        ..Default::default()
    };

    // The scope stays local to the test thread, like a Search submitted offline.
    let results = with_cached_downloads_only(|| {
        search_advanced_with_geocoder(&database, &query, 50, |_| {
            panic!("a cached-only search submitted an address for geocoding");
        })
    })
    .unwrap();
    assert!(matches!(&results[..], [SearchResult::Location(result)]
        if result.description == "Zip Center"));
}

#[test]
fn offline_refresh_returns_before_touching_the_archive() {
    let _offline = TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let occupied = directory.path().join("occupied");
    std::fs::write(&occupied, b"existing data").unwrap();

    // A file at the cache path prevents the old code from reaching HTTP.
    let error = download_fcc_archive(&occupied, |_, _| unreachable!()).unwrap_err();
    assert_eq!(error.to_string(), "downloads are offline or canceled");
    assert_eq!(std::fs::read(&occupied).unwrap(), b"existing data");
}

#[test]
fn offline_nearby_geocoding_returns_before_loading_the_postal_index() {
    let _offline = TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("missing_dir").join("amateur.sqlite");
    let bounds = HamBounds {
        west: -123.0,
        south: 47.0,
        east: -122.0,
        north: 48.0,
    };

    // SQLite rejects this path before the old code can contact Census.
    let error = geocode_missing_nearby(
        &database,
        bounds,
        0.0,
        &HamFilter::default(),
        |_, _, _| unreachable!(),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "downloads are offline or canceled");
    assert!(!database.exists());
}

#[test]
fn active_is_the_only_default_status() {
    let filter = HamFilter::default();
    assert!(filter.active);
    assert!(!filter.expired);
    assert!(!filter.canceled);
    assert!(!filter.terminated);
}

#[test]
fn parses_full_us_addresses() {
    let parsed1 = parse_full_address("555 233RD AVE CityName, WA 95558").unwrap();
    assert_eq!(parsed1.street, "555 233RD AVE");
    assert_eq!(parsed1.city, "CityName");
    assert_eq!(parsed1.state, "WA");
    assert_eq!(parsed1.zip, "95558");

    let parsed2 = parse_full_address("915 NW 45TH ST SEATTLE, WA 98107").unwrap();
    assert_eq!(parsed2.street, "915 NW 45TH ST");
    assert_eq!(parsed2.city, "SEATTLE");
    assert_eq!(parsed2.state, "WA");
    assert_eq!(parsed2.zip, "98107");

    let parsed3 = parse_full_address("123 Main St, Seattle, WA 98101").unwrap();
    assert_eq!(parsed3.street, "123 Main St");
    assert_eq!(parsed3.city, "Seattle");
    assert_eq!(parsed3.state, "WA");
    assert_eq!(parsed3.zip, "98101");

    // No comma and no street suffix: leading words of a multi-word city stay with the city.
    let parsed4 = parse_full_address("100 Broadway New York NY 10001").unwrap();
    assert_eq!(parsed4.street, "100 Broadway");
    assert_eq!(parsed4.city, "New York");
    let parsed5 = parse_full_address("9 Broadway Salt Lake City UT 84101").unwrap();
    assert_eq!(parsed5.street, "9 Broadway");
    assert_eq!(parsed5.city, "Salt Lake City");
    let parsed6 = parse_full_address("100 Broadway Seattle WA 98101").unwrap();
    assert_eq!(parsed6.street, "100 Broadway");
    assert_eq!(parsed6.city, "Seattle");

    assert!(parse_full_address("Just a street name").is_none());
    assert!(parse_full_address("K7WIL").is_none());
}

#[test]
fn normalizes_fcc_dates() {
    assert_eq!(
        normalize_fcc_date("07/21/2017").as_deref(),
        Some("2017-07-21")
    );
    assert_eq!(normalize_fcc_date(""), None);
}

#[test]
fn canonical_address_is_case_and_space_insensitive() {
    assert_eq!(
        normalize_address(" 123  Main St ", "Seattle", "wa", "98101"),
        "v1|123 MAIN ST|SEATTLE|WA|98101"
    );
}

#[test]
fn nearby_scope_excludes_distant_zip_regions() {
    let root = std::env::temp_dir().join(format!(
        "ridgecast-amateur-scope-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let database = root.join("amateur.sqlite");
    initialize_database(&database).unwrap();
    let mut conn = open_connection(&database).unwrap();
    conn.execute(
        "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('98101', 47.61, -122.33)",
        [],
    )
    .unwrap();
    let zip_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO zip_centroid_rtree
         (zip_id, min_lon, max_lon, min_lat, max_lat)
         VALUES (?1, -122.33, -122.33, 47.61, 47.61)",
        [zip_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO zip_centroid(zip, lat, lon) VALUES ('35203', 33.52, -86.81)",
        [],
    )
    .unwrap();
    let zip_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO zip_centroid_rtree
         (zip_id, min_lon, max_lon, min_lat, max_lat)
         VALUES (?1, -86.81, -86.81, 33.52, 33.52)",
        [zip_id],
    )
    .unwrap();

    prepare_nearby_zip_scope(
        &mut conn,
        HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
    )
    .unwrap();
    let washington: bool = conn
        .query_row("SELECT address_is_nearby('98101')", [], |row| row.get(0))
        .unwrap();
    let washington_po_box_prefix: bool = conn
        .query_row("SELECT address_is_nearby('98199')", [], |row| row.get(0))
        .unwrap();
    let alabama: bool = conn
        .query_row("SELECT address_is_nearby('35203')", [], |row| row.get(0))
        .unwrap();
    assert!(washington);
    assert!(washington_po_box_prefix);
    assert!(!alabama);
    prepare_nearby_zip_scope(
        &mut conn,
        HamBounds {
            west: -122.31,
            south: 47.61,
            east: -122.30,
            north: 47.62,
        },
    )
    .unwrap();
    let near_tight_view: bool = conn
        .query_row("SELECT address_is_nearby('98101')", [], |row| row.get(0))
        .unwrap();
    assert!(near_tight_view);
    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn imports_and_queries_a_small_catalog() {
    let root = std::env::temp_dir().join(format!(
        "ridgecast-amateur-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("HD.dat"),
        "HD|1|||K1NEW|A|HA|01/01/2025|01/01/2035|\n",
    )
    .unwrap();
    std::fs::write(source.join("AM.dat"), "AM|1|||K1NEW|T|\n").unwrap();
    std::fs::write(source.join("HS.dat"), "HS|1||K1NEW|01/01/2025|LIISS \n").unwrap();
    let mut entity = vec![""; 30];
    entity[0] = "EN";
    entity[1] = "1";
    entity[4] = "K1NEW";
    entity[7] = "NEW, HAM";
    entity[15] = "123 Main St";
    entity[16] = "Seattle";
    entity[17] = "WA";
    entity[18] = "98101";
    std::fs::write(source.join("EN.dat"), format!("{}\n", entity.join("|"))).unwrap();
    std::fs::write(
        source.join("counts"),
        "File Creation Date: Wed Jan  1 05:00:00 EST 2025\n",
    )
    .unwrap();

    let database = root.join("amateur.sqlite");
    let metadata = import_directory(&database, &source, |_, _| {}).unwrap();
    assert_eq!(metadata.license_count, 1);
    assert_eq!(metadata.active_count, 1);

    let conn = open_connection(&database).unwrap();
    let address_id: i64 = conn
        .query_row("SELECT address_id FROM address", [], |row| row.get(0))
        .unwrap();
    conn.execute(
        "INSERT INTO geocode
         (address_id, provider, provider_version, status, lat, lon, quality,
          attempted_at_unix)
         VALUES (?1, 'test', '1', 'match', 47.61, -122.33, 'Exact', 0)",
        [address_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO geocode_rtree
         (address_id, min_lon, max_lon, min_lat, max_lat)
         VALUES (?1, -122.33, -122.33, 47.61, 47.61)",
        [address_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO address
         (normalized, street, city, state, zip)
         VALUES ('125 main st|seattle|wa|98101',
                 '125 Main St', 'Seattle', 'WA', '98101')",
        [],
    )
    .unwrap();
    let nearby_address_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO license
         (uls_id, callsign, status, radio_service, first_seen_date,
          operator_class, entity_name, address_id)
         VALUES (2, 'K1CLOSE', 'A', 'HA', '2025-01-01',
                 'G', 'CLOSE, HAM', ?1)",
        [nearby_address_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO geocode
         (address_id, provider, provider_version, status, lat, lon, quality,
          attempted_at_unix)
         VALUES (?1, 'test', '1', 'match', 47.6101, -122.3301, 'Exact', 0)",
        [nearby_address_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO geocode_rtree
         (address_id, min_lon, max_lon, min_lat, max_lat)
         VALUES (?1, -122.3301, -122.3301, 47.6101, 47.6101)",
        [nearby_address_id],
    )
    .unwrap();
    drop(conn);

    let markers = query_markers(
        &database,
        HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        14.0,
        &HamFilter::default(),
        false,
    )
    .unwrap();
    assert_eq!(
        markers.len(),
        2,
        "nearby licenses should remain separate below the cluster threshold"
    );
    let marker = markers
        .iter()
        .find(|marker| marker.representative_callsign == "K1NEW")
        .unwrap();
    assert_eq!(marker.representative_operator_class, "T");
    assert_eq!(marker.address_count, 1);
    assert_eq!(marker.location_count, 1);
    let license = marker.single.as_ref().unwrap();
    assert_eq!(license.callsign, "K1NEW");
    assert_eq!(license.first_seen_date.as_deref(), Some("2025-01-01"));

    let query = AdvancedSearchQuery {
        callsign: "k1n".to_string(),
        ..AdvancedSearchQuery::default()
    };
    let callsigns: Vec<_> = search_advanced(&database, &query, 50)
        .unwrap()
        .into_iter()
        .filter_map(|result| match result {
            SearchResult::Ham(ham) => Some(ham),
            _ => None,
        })
        .collect();
    assert_eq!(callsigns.len(), 1);
    assert_eq!(callsigns[0].callsign, "K1NEW");
    assert_eq!(callsigns[0].lat, Some(47.61));
    assert_eq!(
        callsigns[0]
            .as_geocoded_license()
            .expect("geocoded search result")
            .callsign,
        "K1NEW"
    );

    let mut conn = open_connection(&database).unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO license
                 (uls_id, callsign, status, radio_service, first_seen_date,
                  operator_class, entity_name, address_id)
                 VALUES (?1, ?2, 'A', 'HA', '2025-01-01',
                         'T', 'DENSITY TEST', ?3)",
            )
            .unwrap();
        // Two licenses already exist; 499 more puts the viewport one over
        // the 500-license clustering threshold.
        for index in 0..499_i64 {
            insert
                .execute(params![
                    10_000 + index,
                    format!("KTEST{index:03}"),
                    address_id
                ])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    drop(conn);

    let dense_markers = query_markers(
        &database,
        HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        14.0,
        &HamFilter::default(),
        false,
    )
    .unwrap();
    assert_eq!(dense_markers.len(), 1);
    assert_eq!(dense_markers[0].license_count, HAM_CLUSTER_THRESHOLD + 1);
    assert_eq!(dense_markers[0].location_count, 2);

    let stale_generation = Arc::new(AtomicU64::new(2));
    let canceled = query_markers_cancellable(
        &database,
        HamBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        14.0,
        &HamFilter::default(),
        false,
        stale_generation,
        1,
    );
    assert!(
        canceled.is_err(),
        "SQLite should interrupt a viewport query whose generation is already stale"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn clustering_starts_only_above_the_viewport_threshold() {
    assert!(!should_cluster_hams(HAM_CLUSTER_THRESHOLD));
    assert!(should_cluster_hams(HAM_CLUSTER_THRESHOLD + 1));
}

#[test]
#[ignore = "large integration smoke test requiring a local FCC snapshot"]
fn imports_local_fcc_snapshot() {
    let source = Path::new("amateur");
    if !source.join("HD.dat").is_file() {
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "ridgecast-amateur-full-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let database = root.join("amateur.sqlite");
    let metadata = import_directory(&database, source, |_, _| {}).unwrap();
    assert_eq!(metadata.license_count, 1_690_095);
    assert_eq!(metadata.active_count, 827_267);
    assert!(metadata.total_address_count > 700_000);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn omni_classifies_callsigns_and_rejects_near_misses() {
    use super::omni::{OmniIntent, classify_omni_query};
    for (input, expected_base) in [
        ("K7A", "K7A"),
        ("W1AW", "W1AW"),
        ("K7WIL", "K7WIL"),
        ("AA7A", "AA7A"),
        ("KD7XY", "KD7XY"),
        ("KD7XYZ", "KD7XYZ"),
        ("WA7ABCD", "WA7ABCD"),
        ("2E0ABC", "2E0ABC"),
        ("3DA0RU", "3DA0RU"),
        ("4X1AB", "4X1AB"),
        ("K7*", "K7*"),
        ("KD7*", "KD7*"),
        ("VE7/W7ABC/P", "W7ABC"),
        ("W7ABC-9", "W7ABC"),
        ("KØABC", "K0ABC"),
    ] {
        assert_eq!(
            classify_omni_query(input),
            Some(OmniIntent::Callsign {
                query: input.replace('Ø', "0").to_ascii_uppercase(),
                base_callsign: expected_base.to_string(),
            }),
            "input: {input}"
        );
    }

    for not_callsign in [
        "98101",
        "I5",
        "SR520E",
        "US101",
        "3RD",
        "Node12",
        "Site2B",
        "M1A1",
        "F16",
        "W7",
        "123 Main St",
    ] {
        assert!(
            !matches!(
                classify_omni_query(not_callsign),
                Some(OmniIntent::Callsign { .. })
            ),
            "should not be callsign: {not_callsign}"
        );
    }
}

#[test]
fn omni_classifies_coordinates_with_precision_zoom() {
    use super::omni::{OmniIntent, classify_omni_query};
    for (input, exp_lat, exp_lon, exp_zoom) in [
        ("47.6062, -122.3321", 47.6062, -122.3321, 15.5),
        ("47.606 -122.332", 47.606, -122.332, 14.5),
        ("47.61, -122.33", 47.61, -122.33, 13.0),
        ("47.6, -122.3", 47.6, -122.3, 11.5),
        ("47, -122", 47.0, -122.0, 9.0),
        ("47°36'22.3\"N 122°19'55.6\"W", 47.606194, -122.332111, 15.5),
        ("47° 36.37' N, 122° 19.93' W", 47.606167, -122.332167, 14.5),
        ("122.3321W 47.6062N", 47.6062, -122.3321, 15.5),
    ] {
        match classify_omni_query(input) {
            Some(OmniIntent::Coordinates { lat, lon, zoom }) => {
                assert!((lat - exp_lat).abs() < 1e-4, "{input}: lat {lat}");
                assert!((lon - exp_lon).abs() < 1e-4, "{input}: lon {lon}");
                assert_eq!(zoom, exp_zoom, "{input}: zoom");
            }
            other => panic!("expected Coordinates for {input}, got {other:?}"),
        }
    }

    for not_coords in ["12 34", "123 Main St 98101", "98101"] {
        assert!(
            !matches!(
                classify_omni_query(not_coords),
                Some(OmniIntent::Coordinates { .. })
            ),
            "should not be coordinates: {not_coords}"
        );
    }
}

#[test]
fn omni_classifies_counties_and_mountains_without_street_false_positives() {
    use super::omni::{OmniIntent, classify_omni_query};
    for (input, exp_name, exp_state) in [
        ("King County", "King", None),
        ("King County, WA", "King", Some("WA")),
        ("King Co., Washington", "King", Some("WA")),
        ("Orleans Parish, LA", "Orleans", Some("LA")),
        ("Kenai Peninsula Borough", "Kenai Peninsula", None),
        ("County of Clark", "Clark", None),
    ] {
        assert_eq!(
            classify_omni_query(input),
            Some(OmniIntent::County {
                name: exp_name.to_string(),
                state_code: exp_state.map(str::to_string),
            }),
            "{input}"
        );
    }

    for not_county in ["123 County Rd", "King County Rd", "County Line Rd"] {
        assert!(
            !matches!(
                classify_omni_query(not_county),
                Some(OmniIntent::County { .. })
            ),
            "should not be county: {not_county}"
        );
    }

    for (input, exp_query, exp_state) in [
        ("Mount Rainier", "Mount Rainier", None),
        ("Mt. St. Helens", "Mt. St. Helens", None),
        ("Larch Mountain", "Larch Mountain", None),
        ("Capitol Peak", "Capitol Peak", None),
        ("Tiger Mtn", "Tiger Mtn", None),
        ("Steptoe Butte", "Steptoe Butte", None),
        ("Larch Mountain, WA", "Larch Mountain", Some("Washington")),
    ] {
        assert_eq!(
            classify_omni_query(input),
            Some(OmniIntent::Mountain {
                query: exp_query.to_string(),
                state_filter: exp_state.map(str::to_string),
            }),
            "{input}"
        );
    }

    for addr in [
        "100 Summit Ave",
        "Summit Ave, Seattle, WA",
        "123 Oak Hill Rd",
        "123 Main St, Seattle, WA 98101",
        "Seattle, WA",
        "98101",
        "WA",
        "North Relay",
    ] {
        assert!(
            matches!(classify_omni_query(addr), Some(OmniIntent::Address { .. })),
            "expected Address fallback for {addr}, got {:?}",
            classify_omni_query(addr)
        );
    }
}

#[test]
fn entity_zoom_helpers_match_expected_scales() {
    use super::omni::{ham_zoom_for_quality, node_zoom, peak_zoom_for_elevation};
    assert_eq!(peak_zoom_for_elevation(Some(4392)), 12.0);
    assert_eq!(peak_zoom_for_elevation(Some(1066)), 13.0);
    assert_eq!(peak_zoom_for_elevation(Some(400)), 13.5);
    assert_eq!(peak_zoom_for_elevation(None), 13.0);

    assert_eq!(ham_zoom_for_quality("Exact"), 15.5);
    assert_eq!(ham_zoom_for_quality("ZIP-area centroid"), 12.5);
    assert_eq!(ham_zoom_for_quality("ZIP-prefix centroid"), 10.5);

    assert_eq!(node_zoom(Some(5_000.0)), 14.0);
    assert_eq!(node_zoom(Some(25_000.0)), 13.5);
    assert_eq!(node_zoom(None), 13.5);
}

#[test]
fn county_geojson_cache_offline_and_bbox_proximity_ranking() {
    use super::county::{parse_tigerweb_geojson, search_counties_with_fetcher};
    let geojson = br#"{
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {
                    "NAME": "Clark County",
                    "BASENAME": "Clark",
                    "STATE": "32",
                    "COUNTY": "003",
                    "GEOID": "32003",
                    "CENTLAT": 36.2,
                    "CENTLON": -115.0
                },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[-115.9, 35.0], [-114.0, 35.0], [-114.0, 36.9], [-115.9, 36.9], [-115.9, 35.0]]]
                }
            },
            {
                "type": "Feature",
                "properties": {
                    "NAME": "Clark County",
                    "BASENAME": "Clark",
                    "STATE": "53",
                    "COUNTY": "011",
                    "GEOID": "53011",
                    "CENTLAT": 45.78,
                    "CENTLON": -122.48
                },
                "geometry": {
                    "type": "MultiPolygon",
                    "coordinates": [[[[-122.8, 45.5], [-122.2, 45.5], [-122.2, 46.0], [-122.8, 46.0], [-122.8, 45.5]]]]
                }
            },
            {
                "type": "Feature",
                "properties": { "NAME": "Bad County", "STATE": "53", "GEOID": "53999" },
                "geometry": { "type": "Polygon", "coordinates": [[[999, 999], [999, 999], [999, 999]]] }
            }
        ]
    }"#;
    let parsed = parse_tigerweb_geojson(geojson).unwrap();
    assert_eq!(parsed.len(), 2);

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("amateur.sqlite");

    // Offline with empty cache fails gracefully.
    let err = with_cached_downloads_only(|| {
        search_counties_with_fetcher(&db, "Clark", None, &[], 10, |_, _| unreachable!())
    })
    .unwrap_err();
    assert!(err.to_string().contains("online connection"), "{err}");

    // Online fetch populates cache and ranks Clark County, WA first when node is inside WA bbox.
    // Other fixtures can take the whole process offline through TestOfflineScope.
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let seattle_area_node = [(45.72, -122.30)];
    let results =
        search_counties_with_fetcher(&db, "Clark", None, &seattle_area_node, 10, |_, _| {
            Ok(parsed.clone())
        })
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].state_code, "WA");
    assert_eq!(results[1].state_code, "NV");

    // Subsequent offline lookup hits SQLite cache directly.
    let cached = with_cached_downloads_only(|| {
        search_counties_with_fetcher(&db, "Clark", None, &[(36.1, -115.1)], 10, |_, _| {
            unreachable!("should hit cache")
        })
    })
    .unwrap();
    assert_eq!(cached.len(), 2);
    assert_eq!(cached[0].state_code, "NV");
}

#[test]
fn single_line_address_parses_and_deduplicates_cached_with_census() {
    use super::models::LocationMatch;
    use super::omni::parse_single_line_address;
    use super::search::search_advanced_with_geocoder_ranked;

    let zip_q = parse_single_line_address("98101");
    assert_eq!(zip_q.zip, "98101");
    assert!(zip_q.address.is_empty());

    let state_q = parse_single_line_address("Washington");
    assert_eq!(state_q.state, "WA");

    let city_state = parse_single_line_address("Seattle, WA");
    assert_eq!(city_state.city, "Seattle");
    assert_eq!(city_state.state, "WA");

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("amateur.sqlite");
    initialize_database(&db).unwrap();
    let conn = open_connection(&db).unwrap();
    conn.execute(
        "INSERT INTO address (address_id, normalized, street, city, state, zip)
         VALUES (1, 'v1|123 MAIN ST|SEATTLE|WA|98101', '123 Main St', 'Seattle', 'WA', '98101')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO geocode (address_id, provider, provider_version, status, lat, lon, quality, attempted_at_unix)
         VALUES (1, 'census', '1', 'match', 47.60620, -122.33210, 'Exact', 0)",
        [],
    )
    .unwrap();
    drop(conn);

    let query = parse_single_line_address("123 Main St, Seattle, WA 98101");
    let results = search_advanced_with_geocoder_ranked(&db, &query, 10, &[], |_| {
        vec![LocationMatch {
            label: "123 MAIN ST, SEATTLE, WA, 98101".into(),
            description: "Census Geocoder".into(),
            lat: 47.60621,
            lon: -122.33211,
            zoom: Some(16.0),
        }]
    })
    .unwrap();
    assert_eq!(
        results.len(),
        1,
        "expected cached + Census duplicate to collapse: {results:?}"
    );
}

#[test]
fn proximity_ranking_prefers_matches_near_network_nodes() {
    use super::models::HamCallsignMatch;
    use super::omni::rank_results_by_proximity;

    let mut results = vec![
        SearchResult::Ham(HamCallsignMatch {
            uls_id: 1,
            callsign: "K7FAR".into(),
            status: "A".into(),
            operator_class: "G".into(),
            entity_name: "Far".into(),
            street: String::new(),
            city: "Miami".into(),
            state: "FL".into(),
            zip: "33101".into(),
            lat: Some(25.76),
            lon: Some(-80.19),
            location_quality: "Exact".into(),
        }),
        SearchResult::Ham(HamCallsignMatch {
            uls_id: 2,
            callsign: "K7NEAR".into(),
            status: "A".into(),
            operator_class: "E".into(),
            entity_name: "Near".into(),
            street: String::new(),
            city: "Seattle".into(),
            state: "WA".into(),
            zip: "98101".into(),
            lat: Some(47.61),
            lon: Some(-122.33),
            location_quality: "Exact".into(),
        }),
    ];
    rank_results_by_proximity(&mut results, &[(47.60, -122.32)], None);
    assert!(matches!(&results[0], SearchResult::Ham(h) if h.callsign == "K7NEAR"));
    assert!(matches!(&results[1], SearchResult::Ham(h) if h.callsign == "K7FAR"));
}
