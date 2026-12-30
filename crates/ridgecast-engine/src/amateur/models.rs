//! Catalog record types, filters and display labels.

/// Which licenses the map and queries include. A license is shown when its status flag and
/// its operator-class flag are both on (and, if requested, it is recent). The class flags map
/// to the FCC codes T, G, E, A, N and P; `no_class` covers a blank class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HamFilter {
    pub active: bool,
    pub expired: bool,
    pub canceled: bool,
    pub terminated: bool,
    pub technician: bool,
    pub general: bool,
    pub extra: bool,
    pub advanced: bool,
    pub novice: bool,
    pub technician_plus: bool,
    pub no_class: bool,
    /// Keep only licenses whose first-seen date falls within `recently_licensed_years`.
    pub recently_licensed_only: bool,
    pub recently_licensed_years: u32,
}

impl Default for HamFilter {
    fn default() -> Self {
        Self {
            active: true,
            expired: false,
            canceled: false,
            terminated: false,
            technician: true,
            general: true,
            extra: true,
            advanced: true,
            novice: true,
            technician_plus: true,
            no_class: true,
            recently_licensed_only: false,
            recently_licensed_years: 2,
        }
    }
}

/// What the local catalog holds and where it came from. Counts of addresses cover active
/// licenses only.
#[derive(Clone, Debug, Default)]
pub struct HamCatalogMetadata {
    /// Creation date of the FCC data set, from its `counts` file, when known.
    pub source_created_at: Option<String>,
    /// Unix seconds, UTC.
    pub pulled_at_unix: Option<i64>,
    /// Unix seconds, UTC.
    pub imported_at_unix: Option<i64>,
    pub source: Option<String>,
    pub license_count: u64,
    pub active_count: u64,
    pub geocoded_address_count: u64,
    pub total_address_count: u64,
    pub last_error: Option<String>,
}

/// One geocoded license. The address is the mailing address on file, not an antenna site.
#[derive(Clone, Debug)]
pub struct HamLicense {
    pub uls_id: i64,
    pub callsign: String,
    /// FCC status code (A, E, C or T); see `status_label`.
    pub status: String,
    /// FCC operator-class code; see `class_label`.
    pub operator_class: String,
    /// Current grant date; renewals advance it, so it does not show when the licensee started.
    pub grant_date: Option<String>,
    /// Earliest date in the license's ULS history (see `import_hs`), `YYYY-MM-DD`.
    pub first_seen_date: Option<String>,
    pub expired_date: Option<String>,
    pub entity_name: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub lat: f64,
    pub lon: f64,
    /// Geocoder's match quality for the address.
    pub location_quality: String,
}

impl HamLicense {
    pub fn class_label(&self) -> &'static str {
        class_label(&self.operator_class)
    }

    pub fn status_label(&self) -> &'static str {
        status_label(&self.status)
    }

    /// "street, city state zip" with any blank part left out.
    pub fn display_address(&self) -> String {
        let locality = [self.city.as_str(), self.state.as_str(), self.zip.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        [self.street.as_str(), locality.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One map marker: a single location or a cluster of licenses.
///
/// The bounds are the cluster's grid cell (a point for an unclustered marker); `lat`/`lon` is
/// the average position of its members.
#[derive(Clone, Debug)]
pub struct HamMarker {
    pub lat: f64,
    pub lon: f64,
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub license_count: usize,
    pub address_count: usize,
    /// Distinct coordinates among the members.
    pub location_count: usize,
    /// The smallest callsign and, independently, the smallest class code among the members
    /// (SQL `MIN`), so the two need not belong to the same license.
    pub representative_callsign: String,
    pub representative_operator_class: String,
    /// The full record, set only when the marker holds exactly one license.
    pub single: Option<HamLicense>,
}

/// A callsign search hit. Unlike `HamLicense`, the address may not be geocoded yet, so
/// `lat`/`lon` can be absent.
#[derive(Clone, Debug)]
pub struct HamCallsignMatch {
    pub uls_id: i64,
    pub callsign: String,
    pub status: String,
    pub operator_class: String,
    pub entity_name: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub location_quality: String,
}

impl HamCallsignMatch {
    pub fn status_label(&self) -> &'static str {
        status_label(&self.status)
    }

    pub fn class_label(&self) -> &'static str {
        class_label(&self.operator_class)
    }

    pub fn display_address(&self) -> String {
        let locality = [self.city.as_str(), self.state.as_str(), self.zip.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        [self.street.as_str(), locality.as_str()]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Converts to a `HamLicense`, or `None` when there is no location. The grant, first-seen
    /// and expiry dates are not carried by a search hit and come back empty.
    pub fn as_geocoded_license(&self) -> Option<HamLicense> {
        Some(HamLicense {
            uls_id: self.uls_id,
            callsign: self.callsign.clone(),
            status: self.status.clone(),
            operator_class: self.operator_class.clone(),
            grant_date: None,
            first_seen_date: None,
            expired_date: None,
            entity_name: self.entity_name.clone(),
            street: self.street.clone(),
            city: self.city.clone(),
            state: self.state.clone(),
            zip: self.zip.clone(),
            lat: self.lat?,
            lon: self.lon?,
            location_quality: self.location_quality.clone(),
        })
    }
}

/// Fields of the advanced search box. Blank fields are ignored; see `is_empty`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdvancedSearchQuery {
    pub callsign: String,
    pub name: String,
    pub address: String,
    pub city: String,
    pub county: String,
    pub state: String,
    pub zip: String,
    pub latlon: String,
    pub node: String,
}

impl AdvancedSearchQuery {
    pub fn is_empty(&self) -> bool {
        self.callsign.trim().is_empty()
            && self.name.trim().is_empty()
            && self.address.trim().is_empty()
            && self.city.trim().is_empty()
            && self.county.trim().is_empty()
            && self.state.trim().is_empty()
            && self.zip.trim().is_empty()
            && self.latlon.trim().is_empty()
            && self.node.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocationMatch {
    pub label: String,
    pub description: String,
    pub lat: f64,
    pub lon: f64,
    pub zoom: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CountyMatch {
    pub geoid: String,
    pub name: String,
    pub state_code: String,
    pub state_name: String,
    pub lat: f64,
    pub lon: f64,
    pub min_lon: f64,
    pub max_lon: f64,
    pub min_lat: f64,
    pub max_lat: f64,
    /// Exterior/interior polygon rings in `(lat, lon)` degrees.
    pub rings: Vec<Vec<(f64, f64)>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PeakMatch {
    pub name: String,
    pub county: String,
    pub state: String,
    pub lat: f64,
    pub lon: f64,
    pub elevation_m: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct NodeMatch {
    pub id: crate::graph::models::NodeId,
    pub name: String,
    pub shortname: Option<String>,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Clone, Debug)]
pub enum SearchResult {
    Ham(HamCallsignMatch),
    Location(LocationMatch),
    Node(NodeMatch),
    Peak(PeakMatch),
    County(CountyMatch),
}

impl SearchResult {
    /// Representative `(lat, lon)` point for this search result, if geocoded.
    pub fn coords(&self) -> Option<(f64, f64)> {
        match self {
            Self::Ham(h) => match (h.lat, h.lon) {
                (Some(lat), Some(lon)) => Some((lat, lon)),
                _ => None,
            },
            Self::Location(l) => Some((l.lat, l.lon)),
            Self::Node(n) => Some((n.lat, n.lon)),
            Self::Peak(p) => Some((p.lat, p.lon)),
            Self::County(c) => Some((c.lat, c.lon)),
        }
    }

    /// Shortest Haversine distance in meters from any reference point `(lat, lon)`.
    ///
    /// For counties, reference points are clamped onto the county's bounding box so a
    /// county containing a network node scores `0.0`. Returns `None` when
    /// `reference_points` is empty or the result lacks coordinates.
    pub fn nearest_reference_distance_m(&self, reference_points: &[(f64, f64)]) -> Option<f64> {
        if reference_points.is_empty() {
            return None;
        }
        use crate::engine::terrain::haversine_distance_m;
        match self {
            Self::County(c) => reference_points
                .iter()
                .map(|&(lat, lon)| {
                    let clamped_lat = lat.clamp(c.min_lat, c.max_lat);
                    let clamped_lon = lon.clamp(c.min_lon, c.max_lon);
                    haversine_distance_m(lat, lon, clamped_lat, clamped_lon)
                })
                .min_by(f64::total_cmp),
            other => {
                let (tlat, tlon) = other.coords()?;
                reference_points
                    .iter()
                    .map(|&(lat, lon)| haversine_distance_m(lat, lon, tlat, tlon))
                    .min_by(f64::total_cmp)
            }
        }
    }
}

/// A lon/lat box in degrees. Does not handle crossing the antimeridian: `west` must be less
/// than `east`.
#[derive(Clone, Copy, Debug)]
pub struct HamBounds {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// Display name for an FCC license status code ("Unknown" for anything unrecognised).
pub fn status_label(code: &str) -> &'static str {
    match code.trim() {
        "A" => "Active",
        "E" => "Expired",
        "C" => "Canceled",
        "T" => "Terminated",
        _ => "Unknown",
    }
}

/// Display name for an FCC operator-class code. Advanced, Novice and Technician Plus are no
/// longer issued but remain in the data.
pub fn class_label(code: &str) -> &'static str {
    match code.trim() {
        "T" => "Technician",
        "G" => "General",
        "E" => "Amateur Extra",
        "A" => "Advanced",
        "N" => "Novice",
        "P" => "Technician Plus",
        _ => "No operator class",
    }
}
