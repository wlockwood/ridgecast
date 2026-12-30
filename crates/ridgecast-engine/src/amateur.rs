//! Local FCC Universal Licensing System (ULS) amateur-license catalog.
//!
//! FCC records remain a map/search overlay until the user explicitly turns one
//! into a planning node.  The catalog is backed by SQLite so the full national
//! data set never needs to be resident in application memory.

mod address;
mod county;
mod geocode;
mod import;
mod models;
mod nearby;
mod omni;
mod query;
mod schema;
mod search;
#[cfg(test)]
mod tests;

pub use address::{ParsedAddress, normalize_address, parse_full_address};
pub use county::{lookup_state, parse_explicit_county_query, search_counties, state_by_fips};
pub use geocode::{GeocodeOutcome, geocode_one_line, geocode_one_line_detailed};
pub use import::{download_fcc_archive, import_directory, import_zip};
pub use models::{
    AdvancedSearchQuery, CountyMatch, HamBounds, HamCallsignMatch, HamCatalogMetadata, HamFilter,
    HamLicense, HamMarker, LocationMatch, NodeMatch, PeakMatch, SearchResult, class_label,
    status_label,
};
pub use nearby::{
    geocode_missing_nearby, geocode_search_matches, geocode_view_and_neighbors,
    geocode_view_supported,
};
pub use omni::{
    OmniIntent, classify_omni_query, coordinate_zoom_for_input, ham_zoom_for_quality,
    location_zoom_for_result, looks_like_callsign, node_zoom, parse_single_line_address,
    parse_strict_coordinates, peak_zoom_for_elevation, rank_results_by_proximity,
};
#[cfg(test)]
pub use query::query_markers;
pub use query::{query_licenses_in_bounds, query_markers_cancellable};
pub use schema::{database_path, initialize_database, load_metadata, store_last_error};
pub use search::{
    get_state_location, search_advanced, search_advanced_ranked, search_fcc_freeform,
};

pub const FCC_AMATEUR_URL: &str = "https://data.fcc.gov/download/pub/uls/complete/l_amat.zip";
pub const CENSUS_ZCTA_URL: &str = "https://www2.census.gov/geo/docs/maps-data/data/gazetteer/2025_Gazetteer/2025_Gaz_zcta_national.zip";
