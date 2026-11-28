//! Querying the FCC amateur license catalogue.
//!
//! RidgeCast keeps a local SQLite copy of the FCC ULS amateur database, so
//! "who is licensed near here" is answerable offline once the catalogue is
//! imported. That matters for planning: a licensed operator at a good address is
//! a candidate site, and a cluster of them is a community worth covering.
//!
//! The catalogue is not shipped. It is downloaded — hundreds of megabytes — and
//! imported once, which is why that is a job rather than a call.
//!
//! # A caveat worth passing on
//!
//! License addresses are where the licensee receives post, not where their
//! antenna is. For a club or a repeater trustee they are often a mailing address
//! with no radio at it. Treat a license as evidence that someone is nearby, not
//! as a site.

use super::engine::Engine;
use super::jobs::JobContext;
use super::session::Bounds;
use crate::amateur::{HamBounds, HamFilter, HamLicense};
use std::path::PathBuf;

/// The most licenses a single bounds query will return.
///
/// A query over a whole state matches tens of thousands of rows, which is neither
/// useful to read nor cheap to serialise. The desktop application bounds this
/// with a viewport; a headless caller needs the limit stated instead.
pub const MAX_LICENCES_PER_QUERY: usize = 500;

/// Where the catalogue lives for a given engine.
pub fn catalogue_path(engine: &Engine) -> PathBuf {
    crate::amateur::database_path(Some(engine.cache_root()))
}

/// What the local catalogue currently holds.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CatalogueStatus {
    pub present: bool,
    pub path: PathBuf,
    pub license_count: u64,
    pub active_count: u64,
    /// How many license addresses have coordinates. An address without them
    /// cannot be placed on a map or used as a candidate site.
    pub geocoded_address_count: u64,
    pub total_address_count: u64,
    /// When the FCC published the data this was built from.
    pub source_created_at: Option<String>,
    /// When it was imported here.
    pub imported_utc: Option<String>,
    pub last_error: Option<String>,
    pub guidance: String,
}

/// Reports what the local catalogue holds, without touching the network.
pub fn status(engine: &Engine) -> CatalogueStatus {
    let path = catalogue_path(engine);
    if !path.exists() {
        return CatalogueStatus {
            present: false,
            path,
            license_count: 0,
            active_count: 0,
            geocoded_address_count: 0,
            total_address_count: 0,
            source_created_at: None,
            imported_utc: None,
            last_error: None,
            guidance: "No amateur catalogue is present. Run refresh_amateur_catalogue to \
                       download and import it; it is a large download and takes a while."
                .to_string(),
        };
    }

    match crate::amateur::load_metadata(&path) {
        Ok(metadata) => {
            let imported_utc = metadata
                .imported_at_unix
                .and_then(|seconds| u64::try_from(seconds).ok())
                .map(crate::timestamp::format_utc);
            let ungeocoded = metadata
                .total_address_count
                .saturating_sub(metadata.geocoded_address_count);
            let mut guidance = format!(
                "{} license(s) held, {} of them active.",
                metadata.license_count, metadata.active_count
            );
            if ungeocoded > 0 {
                // Worth saying: a bounds query silently cannot see these, which
                // otherwise reads as "nobody is licensed there".
                guidance.push_str(&format!(
                    " {ungeocoded} address(es) have no coordinates and will not appear in a \
                     bounds query."
                ));
            }
            CatalogueStatus {
                present: true,
                path,
                license_count: metadata.license_count,
                active_count: metadata.active_count,
                geocoded_address_count: metadata.geocoded_address_count,
                total_address_count: metadata.total_address_count,
                source_created_at: metadata.source_created_at,
                imported_utc,
                last_error: metadata.last_error,
                guidance,
            }
        }
        Err(error) => CatalogueStatus {
            present: true,
            path,
            license_count: 0,
            active_count: 0,
            geocoded_address_count: 0,
            total_address_count: 0,
            source_created_at: None,
            imported_utc: None,
            last_error: Some(error.to_string()),
            guidance: "The catalogue file exists but could not be read. Re-run \
                       refresh_amateur_catalogue to rebuild it."
                .to_string(),
        },
    }
}

/// Which licenses to include.
#[derive(Clone, Copy, Debug)]
pub struct LicenseFilter {
    /// Include only licenses that are currently valid. On by default: an expired
    /// license is rarely a useful planning signal.
    pub active_only: bool,
}

impl Default for LicenseFilter {
    fn default() -> Self {
        Self { active_only: true }
    }
}

impl LicenseFilter {
    fn to_ham_filter(self) -> HamFilter {
        HamFilter {
            active: true,
            expired: !self.active_only,
            canceled: !self.active_only,
            terminated: !self.active_only,
            // Every class: filtering by class is a display choice in the
            // application, and excluding one here would silently drop operators.
            technician: true,
            general: true,
            extra: true,
            advanced: true,
            novice: true,
            technician_plus: true,
            no_class: true,
            recently_licensed_only: false,
            recently_licensed_years: 0,
        }
    }
}

/// One license, as reported to a caller.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LicenseView {
    pub callsign: String,
    pub name: String,
    pub operator_class: String,
    pub status: String,
    pub city: String,
    pub state: String,
    pub lat: f64,
    pub lon: f64,
    /// How the coordinates were arrived at. A rooftop-quality match is a real
    /// address; a ZIP-centroid one could be a mile out.
    pub location_quality: String,
}

impl From<HamLicense> for LicenseView {
    fn from(license: HamLicense) -> Self {
        Self {
            callsign: license.callsign,
            name: license.entity_name,
            operator_class: license.operator_class,
            status: license.status,
            city: license.city,
            state: license.state,
            lat: license.lat,
            lon: license.lon,
            location_quality: license.location_quality,
        }
    }
}

/// What a bounds query found.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LicenseQueryOutcome {
    pub bounds: Bounds,
    pub licenses: Vec<LicenseView>,
    /// Whether the result was cut at the limit, so there are more.
    pub truncated: bool,
    pub notes: Vec<String>,
    pub summary: String,
}

/// Finds licensed operators inside `bounds`, at most `limit` (clamped to
/// [`MAX_LICENCES_PER_QUERY`]). Errors if the bounds are invalid or no catalogue is present.
/// Blocking SQLite I/O: call from a worker, not an interactive path.
pub fn licenses_in_bounds(
    engine: &Engine,
    bounds: Bounds,
    filter: LicenseFilter,
    limit: usize,
) -> Result<LicenseQueryOutcome, String> {
    bounds.validate()?;
    let path = catalogue_path(engine);
    if !path.exists() {
        return Err(
            "no amateur catalogue is present. Run refresh_amateur_catalogue first; it is a large \
             download."
                .to_string(),
        );
    }
    let limit = limit.clamp(1, MAX_LICENCES_PER_QUERY);

    // Asking for one more than the limit is how truncation is detected without a
    // second counting query.
    let found = crate::amateur::query_licenses_in_bounds(
        &path,
        HamBounds {
            west: bounds.min_lon,
            south: bounds.min_lat,
            east: bounds.max_lon,
            north: bounds.max_lat,
        },
        &filter.to_ham_filter(),
        limit + 1,
    )
    .map_err(|error| format!("could not query the amateur catalogue: {error}"))?;

    let truncated = found.len() > limit;
    let licenses: Vec<LicenseView> = found.into_iter().take(limit).map(Into::into).collect();

    let mut notes = vec![
        "A license address is where the licensee receives post, not where their antenna is. For \
         a club or a repeater trustee it is often a mailing address with no radio at it."
            .to_string(),
    ];
    if truncated {
        notes.push(format!(
            "More than {limit} licenses fall in this area and the list is cut. The cut is \
             ALPHABETICAL BY CALLSIGN -- not by distance, signal or anything meaningful, just \
             the first {limit} callsigns in order. These are not a sample of the area, and a \
             ranking built from them is biased towards early letters. To compare operators, \
             narrow the bounds until the result is no longer truncated."
        ));
    }
    if filter.active_only {
        notes.push("Expired, cancelled and terminated licenses were excluded.".to_string());
    }

    let summary = if licenses.is_empty() {
        "No licensed operators are recorded in this area. Note that addresses without \
         coordinates never appear in a bounds query, so this is not proof that nobody is there."
            .to_string()
    } else {
        format!(
            "{} licensed operator(s) in this area{}.",
            licenses.len(),
            if truncated {
                ", and more beyond the limit"
            } else {
                ""
            }
        )
    };

    Ok(LicenseQueryOutcome {
        bounds,
        licenses,
        truncated,
        notes,
        summary,
    })
}

/// Looks up one callsign (case-insensitive exact match). `Ok(None)` means no such license is held.
/// Blocking SQLite I/O: call from a worker, not an interactive path.
pub fn find_callsign(engine: &Engine, callsign: &str) -> Result<Option<LicenseView>, String> {
    let trimmed = callsign.trim();
    if trimmed.is_empty() {
        return Err("give a callsign to look up".to_string());
    }
    let path = catalogue_path(engine);
    if !path.exists() {
        return Err(
            "no amateur catalogue is present. Run refresh_amateur_catalogue first.".to_string(),
        );
    }

    let query = crate::amateur::AdvancedSearchQuery {
        callsign: trimmed.to_string(),
        ..Default::default()
    };
    let results = crate::amateur::search_advanced(&path, &query, 8)
        .map_err(|error| format!("could not search the amateur catalogue: {error}"))?;

    Ok(results.into_iter().find_map(|result| match result {
        crate::amateur::SearchResult::Ham(matched)
            if matched.callsign.eq_ignore_ascii_case(trimmed) =>
        {
            Some(LicenseView {
                callsign: matched.callsign,
                name: matched.entity_name,
                operator_class: matched.operator_class,
                status: matched.status,
                city: matched.city,
                state: matched.state,
                // A license with no coordinates cannot be placed; reported as zero
                // here only because the view has nowhere else to put it, which is
                // why `location_quality` has to be read alongside.
                lat: matched.lat.unwrap_or(0.0),
                lon: matched.lon.unwrap_or(0.0),
                location_quality: matched.location_quality,
            })
        }
        _ => None,
    }))
}

/// Downloads and imports the FCC catalogue, replacing whatever is held.
///
/// Called from inside a job: this blocks for as long as the download takes.
pub fn refresh(engine: &Engine, context: &JobContext) -> Result<CatalogueStatus, String> {
    let cache_root = engine.cache_root().to_path_buf();
    context.set_phase("downloading the FCC archive");

    let archive = crate::amateur::download_fcc_archive(&cache_root, |done, total| {
        context.set_progress(done as u64, total.map(|total| total as u64));
    })
    .map_err(|error| format!("could not download the FCC archive: {error}"))?;
    context.check()?;

    context.set_phase("importing licenses");
    let path = catalogue_path(engine);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    crate::amateur::initialize_database(&path)
        .map_err(|error| format!("could not prepare the catalogue: {error}"))?;
    // The import reports which table it is loading, which is the only progress
    // signal it has; rows are not counted ahead of time.
    crate::amateur::import_zip(&path, &archive, |stage: &str, rows: usize| {
        context.set_phase(format!("importing {stage} ({rows} rows)"));
    })
    .map_err(|error| format!("could not import the FCC archive: {error}"))?;

    Ok(status(engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_filter_excludes_dead_licenses() {
        // An expired license is rarely a useful planning signal, and including
        // them by default would inflate every count.
        let filter = LicenseFilter::default();
        assert!(filter.active_only);
        let ham = filter.to_ham_filter();
        assert!(ham.active);
        assert!(!ham.expired);
        assert!(!ham.canceled);
        assert!(!ham.terminated);
    }

    #[test]
    fn including_everything_keeps_the_dead_ones() {
        let ham = LicenseFilter { active_only: false }.to_ham_filter();
        assert!(ham.active && ham.expired && ham.canceled && ham.terminated);
    }

    #[test]
    fn every_operator_class_is_included() {
        // Class is a display choice in the application; excluding one here would
        // silently drop operators from a planning answer.
        let ham = LicenseFilter::default().to_ham_filter();
        assert!(
            ham.technician
                && ham.general
                && ham.extra
                && ham.advanced
                && ham.novice
                && ham.technician_plus
                && ham.no_class
        );
    }

    #[test]
    fn a_blank_callsign_is_refused() {
        let engine = test_engine();
        assert!(find_callsign(&engine, "   ").is_err());
    }

    #[test]
    fn a_missing_catalogue_says_how_to_get_one() {
        let engine = test_engine();
        let status = status(&engine);
        if status.present {
            // A real catalogue is installed on this machine; nothing to assert.
            return;
        }
        assert!(
            status.guidance.contains("refresh_amateur_catalogue"),
            "{}",
            status.guidance
        );
        let error = licenses_in_bounds(
            &engine,
            Bounds::around(47.5, -122.0, 5_000.0),
            LicenseFilter::default(),
            10,
        )
        .unwrap_err();
        assert!(error.contains("refresh_amateur_catalogue"), "{error}");
    }

    /// An engine rooted at a directory with no catalogue in it.
    fn test_engine() -> super::super::engine::TestEngine {
        super::super::engine::TestEngine::new()
    }
}
