//! Tool parameters.
//!
//! Nearly every field carries a `#[schemars(description)]`, because those descriptions
//! are the only documentation the calling model sees. A `///` comment on a field also
//! becomes its schema description, so use plain `//` for maintainer-only notes. Descriptions
//! are written for a reader who knows the person's request but not RidgeCast: units are always
//! stated, and a field whose wrong value would silently produce a plausible but
//! misleading answer says so.

use schemars::JsonSchema;
use serde::Deserialize;

/// A geographic extent. Used wherever an operation is bounded to an area.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BoundsParam {
    #[schemars(description = "Southern edge, degrees latitude (-90 to 90).")]
    pub min_lat: f64,
    #[schemars(description = "Western edge, degrees longitude (-180 to 180).")]
    pub min_lon: f64,
    #[schemars(description = "Northern edge, degrees latitude. Must be north of min_lat.")]
    pub max_lat: f64,
    #[schemars(description = "Eastern edge, degrees longitude. Must be east of min_lon.")]
    pub max_lon: f64,
}

impl From<BoundsParam> for ridgecast_engine::headless::Bounds {
    fn from(value: BoundsParam) -> Self {
        Self {
            min_lat: value.min_lat,
            min_lon: value.min_lon,
            max_lat: value.max_lat,
            max_lon: value.max_lon,
        }
    }
}

/// An area given either as an explicit box or as a radius around a point.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AreaParam {
    #[schemars(
        description = "Explicit bounding box. Give this or centre_lat/centre_lon/radius_m."
    )]
    pub bounds: Option<BoundsParam>,
    #[schemars(description = "Centre latitude, when giving a radius instead of a box.")]
    pub centre_lat: Option<f64>,
    #[schemars(description = "Centre longitude, when giving a radius instead of a box.")]
    pub centre_lon: Option<f64>,
    #[schemars(
        description = "Radius in metres around the centre. The scanned area is the square box \
                       enclosing this radius, not a circle."
    )]
    pub radius_m: Option<f64>,
}

impl AreaParam {
    /// Resolves to an extent, refusing an under-specified area rather than
    /// inventing a default one: scanning the wrong place wastes minutes and a
    /// large download.
    pub fn resolve(&self) -> Result<ridgecast_engine::headless::Bounds, String> {
        if let Some(bounds) = &self.bounds {
            let bounds: ridgecast_engine::headless::Bounds = bounds.clone().into();
            bounds.validate()?;
            return Ok(bounds);
        }
        match (self.centre_lat, self.centre_lon, self.radius_m) {
            (Some(lat), Some(lon), Some(radius_m)) => {
                if !(radius_m.is_finite() && radius_m > 0.0) {
                    return Err("radius_m must be a positive number of metres".to_string());
                }
                if radius_m > 200_000.0 {
                    return Err(format!(
                        "radius_m of {radius_m} is larger than 200000; a scan that wide would \
                         download an impractical amount of terrain. Narrow the area."
                    ));
                }
                let bounds = ridgecast_engine::headless::Bounds::around(lat, lon, radius_m);
                bounds.validate()?;
                Ok(bounds)
            }
            _ => {
                Err("give either bounds, or all of centre_lat, centre_lon and radius_m".to_string())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct OpenNetworkParams {
    #[schemars(
        description = "Path to a RidgeCast network file (.ridgecast, .json, .yaml or .yml). Must sit inside an \
                       allowed directory. Nothing is ever opened unless you name it here."
    )]
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CreateNetworkParams {
    #[schemars(
        description = "Operating frequency in MHz (1 to 6000). Defaults to 910.525. Every \
                       prediction depends on this, so set it to the band actually in use."
    )]
    pub frequency_mhz: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SessionParams {
    #[schemars(description = "Session handle returned by open_network or create_network.")]
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SaveNetworkParams {
    #[schemars(description = "Session handle to save.")]
    pub session_id: String,
    #[schemars(
        description = "Destination path (.ridgecast, .json, .yaml or .yml). Must sit inside an allowed \
                       directory. The extension picks the format: .json writes JSON, anything \
                       else writes YAML."
    )]
    pub path: String,
    #[schemars(
        description = "Set true to replace an existing file. Without it, saving over a file \
                       fails, so a guessed filename cannot destroy someone's network."
    )]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct DescribeNetworkParams {
    #[schemars(description = "Session handle to describe.")]
    pub session_id: String,
    #[schemars(
        description = "Include the full node list. Defaults true. Set false for a large network \
                       when only the totals are wanted."
    )]
    pub include_nodes: Option<bool>,
    #[schemars(
        description = "Include calculated links. Defaults false. A freshly opened network has \
                       none until the links are solved."
    )]
    pub include_links: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct MergeNetworkParams {
    #[schemars(description = "Session handle to merge into. It is changed in memory only.")]
    pub session_id: String,
    #[schemars(
        description = "Path of the RidgeCast network file (.ridgecast, .json, .yaml or .yml) to merge in. Must \
                       sit inside an allowed directory."
    )]
    pub path: String,
    #[schemars(
        description = "Groups to add the imported nodes to, by name. A name matching an existing \
                       group reuses it; any other creates a group."
    )]
    pub groups: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct QueryPointParams {
    #[schemars(description = "Latitude in degrees (-90 to 90).")]
    pub lat: f64,
    #[schemars(description = "Longitude in degrees (-180 to 180).")]
    pub lon: f64,
    #[schemars(
        description = "Radius in metres over which population density is averaged. Defaults to \
                       1000. A point sample of a population raster is noisy, so this is averaged."
    )]
    pub population_radius_m: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TerrainProfileParams {
    #[schemars(description = "Start latitude in degrees.")]
    pub from_lat: f64,
    #[schemars(description = "Start longitude in degrees.")]
    pub from_lon: f64,
    #[schemars(description = "End latitude in degrees.")]
    pub to_lat: f64,
    #[schemars(description = "End longitude in degrees.")]
    pub to_lon: f64,
    #[schemars(
        description = "Number of samples along the path (2 to 2000). Omit to get roughly one \
                       sample per 30 m, matching the terrain data's own resolution."
    )]
    pub samples: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TerrainReadinessParams {
    #[serde(flatten)]
    #[schemars(description = "The area to check.")]
    pub area: AreaParam,
}

/// One endpoint of a path: either a node in an open session, or a coordinate.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EndpointParam {
    #[schemars(
        description = "A node in the session, by numeric ID, name or shortname. Requires \
                       session_id. Takes precedence over lat/lon if both are given."
    )]
    pub node: Option<String>,
    #[schemars(description = "Latitude, to evaluate a place that is not a node.")]
    pub lat: Option<f64>,
    #[schemars(description = "Longitude, to evaluate a place that is not a node.")]
    pub lon: Option<f64>,
}

impl EndpointParam {
    /// The `(lat, lon)` pair, or `None` unless both halves were given. Callers check `node`
    /// first, since it takes precedence.
    pub fn coordinate(&self) -> Option<(f64, f64)> {
        match (self.lat, self.lon) {
            (Some(lat), Some(lon)) => Some((lat, lon)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StartInterferenceScenarioParams {
    #[schemars(description = "Session supplying radios, frequency and noise settings.")]
    pub session_id: String,
    #[schemars(description = "Desired transmitter, by node or explicit coordinates.")]
    pub from: EndpointParam,
    #[schemars(description = "Receiver, by node or explicit coordinates.")]
    pub to: EndpointParam,
    #[schemars(description = "Frequency in MHz; omission uses session frequency.")]
    pub frequency_mhz: Option<f64>,
    #[schemars(
        description = "Explicit background policy: selected_floor_includes_interferers (no double counting), selected_floor_excludes_interferers (caller attests absence), or modeled_without_occupancy (ignore measurements and replace traffic prior with these transmitters)."
    )]
    pub background_policy: String,
    #[schemars(
        description = "Up to 64 named transmitting nodes with explicit co-channel power overlap fractions. No adjacent-channel desense is inferred."
    )]
    pub interferers: Vec<InterfererParam>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct InterfererParam {
    #[schemars(description = "Named transmitter node ID, name or shortname.")]
    pub node: String,
    #[schemars(
        description = "Fraction of its received power admitted by this receiver's channel, in 0..1. Zero contributes no power and skips terrain work."
    )]
    pub overlap_fraction: f64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EvaluateLinkParams {
    #[schemars(
        description = "Session holding the nodes. Required if either endpoint is given as a \
                       node name; also supplies the frequency and noise settings."
    )]
    pub session_id: Option<String>,
    #[schemars(description = "The transmitting end.")]
    pub from: EndpointParam,
    #[schemars(description = "The receiving end.")]
    pub to: EndpointParam,
    #[schemars(
        description = "Frequency in MHz. Defaults to the session's frequency, or 910.525 with \
                       no session."
    )]
    pub frequency_mhz: Option<f64>,
    #[schemars(
        description = "What the fade margin is measured against: 'noise_floor' (default, models \
                       the local noise environment) or 'sensitivity' (the receiver's rated \
                       figure, which overstates real range wherever man-made noise exists)."
    )]
    pub reference: Option<String>,
    #[schemars(
        description = "Antenna height in metres for an endpoint given as a coordinate rather \
                       than a node. Defaults to the shared 1.5 m test radio: 22 dBm TX, \
                       0 dBi antenna gain, -100 dBm sensitivity and 2 dB system loss."
    )]
    pub endpoint_antenna_height_m: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SignalAtPointParams {
    #[schemars(description = "Session holding the network to evaluate against.")]
    pub session_id: String,
    #[schemars(description = "Latitude of the place to test.")]
    pub lat: f64,
    #[schemars(description = "Longitude of the place to test.")]
    pub lon: f64,
    #[schemars(
        description = "Receiver antenna height in metres above ground. Defaults to 1.5 m, a \
                       handheld. Raising this materially improves predicted coverage, so set it \
                       to what the person actually has."
    )]
    pub receiver_antenna_height_m: Option<f64>,
    #[schemars(
        description = "Receiver antenna gain in dBi. Defaults to 0 dBi; system loss remains 2 dB."
    )]
    pub receiver_antenna_gain_dbi: Option<f64>,
    #[schemars(
        description = "Receiver transmit power in dBm, used for the uplink direction. Defaults to 22 dBm."
    )]
    pub receiver_tx_power_dbm: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ResolvePlaceParams {
    #[schemars(
        description = "A US street address. City, business, park and landmark names are not \
                       resolved here and are the caller's responsibility; do not send them."
    )]
    pub query: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct JobParams {
    #[schemars(description = "Job handle returned by one of the start_ tools.")]
    pub job_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReportLimitationParams {
    #[schemars(
        description = "One of: missing_capability (RidgeCast cannot do this at all), \
                       not_exposed (RidgeCast can, but no MCP tool reaches it), missing_data \
                       (no terrain, coverage or place data for this), suspect_result (an answer \
                       that looks wrong), awkward_interface (possible, but needlessly hard), \
                       too_slow (worked but unusably slow)."
    )]
    pub kind: String,
    #[schemars(description = "One line summarising the gap. Becomes the entry's heading.")]
    pub summary: String,
    #[schemars(
        description = "What the person actually asked for, in their words where possible. This \
                       is what makes the entry worth acting on."
    )]
    pub request: String,
    #[schemars(
        description = "What you tried: which tools, with what arguments, and what came back."
    )]
    pub attempted: String,
    #[schemars(description = "What was missing, as concretely as you can put it.")]
    pub missing: String,
    #[schemars(description = "What would have been enough, if you have a view. Optional.")]
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AddNodesParams {
    #[schemars(description = "Session to add to. Changed in memory only until you save.")]
    pub session_id: String,
    #[schemars(description = "The nodes to add.")]
    pub nodes: Vec<NewNodeParam>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct NewNodeParam {
    #[schemars(
        description = "Named shared failure domains, such as a generator. Omit to use no groups; [] explicitly supplies none."
    )]
    pub shared_risk_groups: Option<Vec<String>>,
    #[schemars(description = "Node name. Required, and used to identify the node later.")]
    pub name: String,
    #[schemars(description = "Latitude in degrees.")]
    pub lat: f64,
    #[schemars(description = "Longitude in degrees.")]
    pub lon: f64,
    #[schemars(description = "Short label for dense map views. Optional.")]
    pub shortname: Option<String>,
    #[schemars(
        description = "Role: 'repeater' (default), 'user', or 'marker'. A marker is a place of \
                       interest, not a radio."
    )]
    pub role: Option<String>,
    #[schemars(
        description = "System profile to inherit radio settings from, by ID or name. Omit to \
                       use the network's default."
    )]
    pub system: Option<String>,
    #[schemars(description = "Whether the node takes part in predictions. Defaults true.")]
    pub enabled: Option<bool>,
    #[schemars(description = "Mark as part of the intended backbone. Used by network analysis.")]
    pub is_backbone: Option<bool>,
    #[schemars(description = "Override transmit power in dBm.")]
    pub tx_power_dbm: Option<f64>,
    #[schemars(description = "Override receive sensitivity in dBm.")]
    pub rx_sensitivity_dbm: Option<f64>,
    #[schemars(description = "Override antenna gain in dBi.")]
    pub antenna_gain_dbi: Option<f64>,
    #[schemars(description = "Override antenna height in metres (0 to 1000).")]
    pub antenna_height_m: Option<f64>,
    #[schemars(
        description = "What the height is measured from: 'ground' (bare earth) or 'surface' (a \
                       rooftop or canopy, needing LiDAR to mean anything)."
    )]
    pub antenna_height_reference: Option<String>,
    #[schemars(
        description = "Aim the antenna at this bearing in degrees true, which also makes it \
                       directional. Omit for omnidirectional."
    )]
    pub antenna_azimuth_deg: Option<f64>,
    #[schemars(description = "How far to predict coverage around this node, in metres.")]
    pub coverage_range_m: Option<f64>,
}

impl From<NewNodeParam> for ridgecast_engine::headless::NewNode {
    fn from(value: NewNodeParam) -> Self {
        Self {
            name: value.name,
            lat: value.lat,
            lon: value.lon,
            shortname: value.shortname,
            role: value.role,
            system: value.system,
            enabled: value.enabled,
            is_backbone: value.is_backbone,
            shared_risk_groups: value.shared_risk_groups,
            tx_power_dbm: value.tx_power_dbm,
            rx_sensitivity_dbm: value.rx_sensitivity_dbm,
            antenna_gain_dbi: value.antenna_gain_dbi,
            antenna_height_m: value.antenna_height_m,
            antenna_height_reference: value.antenna_height_reference,
            antenna_azimuth_deg: value.antenna_azimuth_deg,
            coverage_range_m: value.coverage_range_m,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RemoveNodesParams {
    #[schemars(description = "Session to remove from.")]
    pub session_id: String,
    #[schemars(
        description = "Nodes to remove, by numeric ID, name or shortname. Every link touching \
                       them is removed too."
    )]
    pub nodes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct UpdateNodeParams {
    #[schemars(
        description = "Replace shared failure domains. Omit to preserve; [] clears all groups."
    )]
    pub shared_risk_groups: Option<Vec<String>>,
    #[schemars(description = "Session holding the node.")]
    pub session_id: String,
    #[schemars(description = "The node to change, by numeric ID, name or shortname.")]
    pub node: String,
    #[schemars(description = "New name.")]
    pub name: Option<String>,
    #[schemars(description = "New latitude.")]
    pub lat: Option<f64>,
    #[schemars(description = "New longitude.")]
    pub lon: Option<f64>,
    #[schemars(description = "New role: 'repeater', 'user' or 'marker'.")]
    pub role: Option<String>,
    #[schemars(description = "New system profile, by ID or name.")]
    pub system: Option<String>,
    #[schemars(description = "Whether the node takes part in predictions.")]
    pub enabled: Option<bool>,
    #[schemars(description = "Mark as part of the intended backbone.")]
    pub is_backbone: Option<bool>,
    #[schemars(description = "Override transmit power in dBm.")]
    pub tx_power_dbm: Option<f64>,
    #[schemars(description = "Override receive sensitivity in dBm.")]
    pub rx_sensitivity_dbm: Option<f64>,
    #[schemars(description = "Override antenna gain in dBi.")]
    pub antenna_gain_dbi: Option<f64>,
    #[schemars(description = "Override antenna height in metres.")]
    pub antenna_height_m: Option<f64>,
    #[schemars(description = "Height reference: 'ground' or 'surface'.")]
    pub antenna_height_reference: Option<String>,
    #[schemars(description = "Aim the antenna at this bearing in degrees true.")]
    pub antenna_azimuth_deg: Option<f64>,
    #[schemars(description = "How far to predict coverage around this node, in metres.")]
    pub coverage_range_m: Option<f64>,
}

impl UpdateNodeParams {
    /// Builds the patch for the headless layer. `None` fields leave the node untouched;
    /// `shortname` and `hidden` are not exposed through this tool and are never changed.
    pub fn to_patch(&self) -> ridgecast_engine::headless::NodePatch {
        ridgecast_engine::headless::NodePatch {
            name: self.name.clone(),
            shortname: None,
            lat: self.lat,
            lon: self.lon,
            role: self.role.clone(),
            system: self.system.clone(),
            enabled: self.enabled,
            hidden: None,
            is_backbone: self.is_backbone,
            shared_risk_groups: self.shared_risk_groups.clone(),
            tx_power_dbm: self.tx_power_dbm,
            rx_sensitivity_dbm: self.rx_sensitivity_dbm,
            antenna_gain_dbi: self.antenna_gain_dbi,
            antenna_height_m: self.antenna_height_m,
            antenna_height_reference: self.antenna_height_reference.clone(),
            antenna_azimuth_deg: self.antenna_azimuth_deg,
            coverage_range_m: self.coverage_range_m,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SiteFinderTargetParam {
    Node(String),
    Point {
        lat: f64,
        lon: f64,
        label: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SiteFinderTargetsParam {
    #[schemars(
        description = "1 to 64 targets. Use a node reference string with session_id, or latitude and longitude with an optional label."
    )]
    pub targets: Vec<SiteFinderTargetParam>,
    #[schemars(
        description = "downlink (default), uplink or two_way, relative to the candidate site."
    )]
    pub direction: Option<String>,
    #[schemars(description = "balanced (default), minimum, mean or usable_sum.")]
    pub scoring: Option<String>,
    #[schemars(
        description = "Optional minimum fade margin in dB for every target in the required direction(s)."
    )]
    pub min_fade_margin_db: Option<f64>,
}

/// Optional hard placement limits. Layer fields are project vector IDs.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PlacementParams {
    pub include: Option<String>,
    pub exclude: Option<String>,
    pub hosts: Option<String>,
    pub require_permission: bool,
    pub roads: Option<String>,
    pub max_access_m: Option<f64>,
    pub max_slope_deg: Option<f64>,
    pub max_height_m: Option<f64>,
    pub cost_per_site: Option<f64>,
    pub budget: Option<f64>,
    pub kits: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StartSiteFinderParams {
    pub placement: Option<PlacementParams>,
    #[schemars(
        description = "Score direct paths to specific targets using Full quality CPU evaluation. Incompatible with population scoring or excluding prior coverage."
    )]
    pub target_points: Option<SiteFinderTargetsParam>,
    #[schemars(
        description = "Optional saved transmitter system ID/name. Requires session_id. Omit for the exact legacy Site Finder transmitter."
    )]
    pub transmitter_system_id: Option<String>,
    #[schemars(
        description = "Optional saved reference receiver system ID/name. Requires session_id. Omit for the exact legacy reference receiver. Azimuth/tilt remain fixed while scanning."
    )]
    pub receiver_system_id: Option<String>,
    #[serde(flatten)]
    #[schemars(description = "The area to search.")]
    pub area: AreaParam,
    #[schemars(
        description = "Spacing between candidate sites in metres (10 to 5000). Defaults to 100. \
                       This dominates the cost: halving it roughly quadruples the work. Use 200 \
                       or more for a first look."
    )]
    pub resolution_m: Option<f64>,
    #[schemars(
        description = "How far coverage is evaluated around each candidate, in metres (500 to \
                       100000). Defaults to 8000."
    )]
    pub range_m: Option<f64>,
    #[schemars(
        description = "Frequency in MHz. Defaults to the session's frequency if session_id is \
                       given, otherwise 910.525."
    )]
    pub frequency_mhz: Option<f64>,
    #[schemars(
        description = "Session supplying the frequency, the coverage thresholds and, with \
                       exclude_existing_coverage, the network already in place."
    )]
    pub session_id: Option<String>,
    #[schemars(
        description = "Where in each cell the candidate is assumed to stand: 'highest' (default, \
                       the best ground in the cell), 'centre', 'average', or \
                       'highest_land_cover'."
    )]
    pub sample_mode: Option<String>,
    #[schemars(
        description = "Whether trees and buildings obstruct the predictions. Defaults true. \
                       Setting false makes every result optimistic."
    )]
    pub use_land_cover_clutter: Option<bool>,
    #[schemars(
        description = "Weight scores by the population each site would reach, so a site covering \
                       houses ranks above one covering empty forest. Needs population data for \
                       the area."
    )]
    pub grade_by_population: Option<bool>,
    #[schemars(
        description = "Model each candidate's own noise environment. Slower but more realistic."
    )]
    pub factor_in_noise: Option<bool>,
    #[schemars(
        description = "How much open water is worth relative to land, 0 to 1. Defaults to 0, \
                       since nobody lives on water."
    )]
    pub water_weight: Option<f64>,
    #[schemars(
        description = "Number of results to return, best first (1 to 200). Defaults to 15."
    )]
    pub keep_best: Option<usize>,
    #[schemars(description = "Use the GPU if one is available. Only applies to the ITM model.")]
    pub use_gpu: Option<bool>,
    #[schemars(
        description = "A coverage_id from start_coverage. Ground that run already serves is \
                       excluded, so candidates rank by the coverage they would ADD rather than \
                       their total. This is what makes 'how should we extend this network?' a \
                       different question from 'where is a good site?': without it, the winner \
                       over a town the network already covers is a hill over that town."
    )]
    pub exclude_coverage_from: Option<String>,
    #[schemars(
        description = "How well-served counts as served, when excluding existing coverage: \
                       'marginal', 'fair' (default) or 'good'. The cutoff comes from the band \
                       thresholds of the run that produced the coverage."
    )]
    pub already_served_at: Option<String>,
    #[schemars(
        description = "Also save every scored cell to this .json file, in the desktop app's Site \
                       Finder results format. export_site_candidates and the app can open it."
    )]
    pub results_path: Option<String>,
    #[schemars(description = "Replace an existing file at results_path. Off by default.")]
    pub overwrite_results: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportSiteCandidatesParams {
    #[schemars(
        description = "Path to a saved Site Finder JSON scan (.json). Must sit inside an allowed directory."
    )]
    pub source_path: String,
    #[schemars(
        description = "Destination file path (.csv for csv format, .geojson or .json for geojson format). Must sit inside an allowed directory."
    )]
    pub destination: String,
    #[schemars(description = "csv or geojson. Coordinate order in GeoJSON is longitude,latitude.")]
    pub format: String,
    #[schemars(
        description = "full (default), top_k or selected; exported scope is explicitly recorded."
    )]
    pub scope: Option<String>,
    // Count of best candidates to keep; valid only with the `top_k` scope.
    pub top_k: Option<usize>,
    #[schemars(
        description = "For selected scope, at most 10000 [latitude,longitude] cell centers from the original scan."
    )]
    pub selected: Option<Vec<[f64; 2]>>,
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SuppliedRepeaterSiteParam {
    pub id: String,
    pub lat: f64,
    pub lon: f64,
    pub provenance: Option<String>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RepeaterExclusionParam {
    pub id: String,
    // `[latitude, longitude]` pairs in degrees: latitude first, unlike GeoJSON.
    pub vertices: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StartRepeaterChainParams {
    pub placement: Option<PlacementParams>,
    #[schemars(
        description = "corridor (default) or supplied. Supplying candidate_sites/candidate_nodes also explicitly selects supplied mode."
    )]
    pub candidate_source: Option<String>,
    #[schemars(
        description = "At most 32 supplied sites, together with candidate_nodes. Stable IDs/provenance are retained; missing land cover remains unavailable."
    )]
    pub candidate_sites: Option<Vec<SuppliedRepeaterSiteParam>>,
    #[schemars(
        description = "Saved marker/node ID/name references supplying feasible candidate coordinates; requires session_id. Combined limit 32."
    )]
    pub candidate_nodes: Option<Vec<String>>,
    #[schemars(
        description = "Explicit exclusion polygons, at most 32 with at most 256 [latitude,longitude] vertices each. Does not infer ownership."
    )]
    pub exclusion_polygons: Option<Vec<RepeaterExclusionParam>>,
    #[schemars(
        description = "Session supplying the frequency, the noise model and, when the endpoints \
                       are named nodes, the nodes themselves."
    )]
    pub session_id: Option<String>,
    #[schemars(description = "Where the route starts.")]
    pub from: EndpointParam,
    #[schemars(description = "Where the route should reach.")]
    pub to: EndpointParam,
    #[schemars(
        description = "Longest single hop in metres (500 to 50000). Defaults to 10000. Shorter \
                       hops give a more robust chain but widen the search."
    )]
    pub max_hop_m: Option<f64>,
    #[schemars(
        description = "Fade margin every hop must achieve in dB, in both directions. Defaults to \
                       0, meaning the link merely closes. Use 10 or more for a route meant to be \
                       reliable."
    )]
    pub minimum_margin_db: Option<f64>,
    #[schemars(
        description = "Land-cover classes to keep relays off, by label (for example 'Evergreen \
                       Forest') or NLCD code. Water, wetlands and permanent ice are always \
                       excluded. This is how a request like 'avoid forest areas' is expressed."
    )]
    pub exclude_land_cover: Option<Vec<String>>,
    #[schemars(
        description = "Land-cover classes relays may stand on, replacing the default set \
                       entirely. Use exclude_land_cover instead unless you mean to enumerate."
    )]
    pub allow_land_cover: Option<Vec<String>>,
    #[schemars(
        description = "Optional network or built-in system profile ID for the proposed repeaters. Defaults to the standard omnidirectional installation."
    )]
    pub relay_system_id: Option<String>,
    #[schemars(
        description = "Antenna height in metres at each proposed relay. Defaults to the selected installation height (6 m with the standard installation)."
    )]
    pub relay_antenna_height_m: Option<f64>,
    #[schemars(description = "Frequency in MHz. Defaults to the session's frequency.")]
    pub frequency_mhz: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SolveLinksParams {
    #[schemars(
        description = "Session whose links to solve. The result is written back into the session, \
                       replacing any links already there."
    )]
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AnalyzeNetworkParams {
    #[schemars(
        description = "Optional Site Finder placement limits for compare_builds only. Layer IDs must be in this session. Selection alone never verifies permission."
    )]
    pub placement: Option<PlacementParams>,
    #[schemars(description = "For compare_builds, maximum kits from 0 through 2 (default 2).")]
    pub kit_budget: Option<u8>,
    #[schemars(
        description = "For compare_builds, rank exact gains in cells (default), population or facilities."
    )]
    pub build_objective: Option<String>,
    #[schemars(
        description = "For compare_builds, count local repeater service without hub reachability. Default false."
    )]
    pub local_service: Option<bool>,
    #[schemars(
        description = "Candidates by ID/name/shortname. For compare_builds choose 1–10 willing nonhub repeaters, all excluded from the baseline. For rank_candidates each is added independently."
    )]
    pub candidates: Option<Vec<String>>,
    #[schemars(
        description = "Run as a cancellable job. Facility service and candidate ranking always return a job handle."
    )]
    pub as_job: Option<bool>,
    #[schemars(
        description = "Independence definition: node (default), edge or risk. Risk counts are bounded lower bounds."
    )]
    pub independence_mode: Option<String>,
    #[schemars(
        description = "Ignore shared risks on endpoints (default true); all routes inherently share their endpoints."
    )]
    pub ignore_endpoint_risk: Option<bool>,
    #[schemars(
        description = "Maximum risk candidate routes (1..128, default64). Enumeration remains bounded and cancellable."
    )]
    pub risk_pool_cap: Option<usize>,
    #[schemars(
        description = "Explicit assumed latency in ms/hop; zero is a genuine zero cost. Omit to use saved profile."
    )]
    pub latency_ms_per_hop: Option<f32>,
    #[schemars(
        description = "Explicitly mark uniform latency unknown, overriding a saved profile."
    )]
    pub latency_unknown: Option<bool>,
    #[schemars(
        description = "Service direction: two_way, downlink or uplink; omit for saved profile/default."
    )]
    pub service_direction: Option<String>,
    #[schemars(
        description = "Use bounded exact throughput contention; omit for saved profile/default."
    )]
    pub exact_contention: Option<bool>,
    #[schemars(
        description = "Use Fast N-1: test articulation points and backbone hubs when accepted links between enabled sites work both ways. With one-way links, test every enabled site. Omit for saved profile/default."
    )]
    pub sweep_articulation_only: Option<bool>,
    #[schemars(
        description = "For group_outage, select 1 to 64 distinct case-sensitive shared risk labels. Requires current all-radio two-way coverage_id."
    )]
    pub risk_groups: Option<Vec<String>>,
    #[schemars(
        description = "For group_outage, remove selected groups together. Default is a separate incident per group."
    )]
    pub joint_outage: Option<bool>,
    #[schemars(description = "Session to analyse. Its links must already be solved.")]
    pub session_id: String,
    #[schemars(
        description = "Which analysis: backbone_connectivity (who can reach a hub), \
                       critical_nodes (whose loss would split the network), best_route, \
                       independent_routes (node/edge/risk independence), node_failure, \
                       full_n_minus_one, group_outage, compare_builds, throughput, facility_service, or rank_candidates."
    )]
    pub analysis: String,
    #[schemars(
        description = "Fade margin in dB a link must have to count as usable. Omit for the saved profile or legacy 0, \
                       meaning any link that closes. The most consequential setting here: raising \
                       it prunes marginal links and can split a network that looked connected."
    )]
    pub minimum_margin_db: Option<f64>,
    #[schemars(
        description = "Route source, by node ID, name or shortname. Needed for the route analyses."
    )]
    pub source: Option<String>,
    #[schemars(description = "Route destination, by node ID, name or shortname.")]
    pub destination: Option<String>,
    #[schemars(description = "The node whose failure to simulate, for node_failure.")]
    pub failed_node: Option<String>,
    #[schemars(description = "What to optimise a route for: fewest_hops (default), \
                       highest_reliability, strongest_weakest_hop (the most robust route), or \
                       lowest_latency, lowest_airtime, or hybrid. Omit for the saved profile.")]
    pub route_goal: Option<String>,
    #[schemars(description = "How many independent routes to look for (1 to 10). Defaults to 3.")]
    pub route_limit: Option<usize>,
    #[schemars(
        description = "Nominal PHY rate in bits per second, for the throughput analysis. Without \
                       it throughput reports unavailable rather than inventing a zero. Meshtastic \
                       LongFast is about 1100; a 250 kbit/s LoRa setting is 250000."
    )]
    pub phy_rate_bps: Option<f64>,
    #[schemars(
        description = "A coverage_id from start_coverage. For full_n_minus_one it adds, to \
                       every row, how many people and coverage cells that failure costs. It \
                       annotates only: the ranking stays topological, so sort on \
                       population_lost yourself if that is the question. Use two_way coverage for \
                       all enabled radios, including candidates and hidden radios."
    )]
    pub coverage_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EditAnalysisInputsParams {
    #[schemars(description = "Session whose authored analysis inputs to edit atomically.")]
    pub session_id: String,
    #[schemars(
        description = "Replace version1 saved profile (name,minimum_margin_db,direction,objective,disjoint_mode,phy_rate_bps,latency_ms_per_hop,exact_contention,sweep_articulation_only,candidate_weights). Omit preserves."
    )]
    pub analysis_profile: Option<serde_json::Value>,
    #[schemars(description = "Remove saved profile; default false.")]
    pub clear_profile: Option<bool>,
    #[schemars(
        description = "Replace facility array. Each entry has id,name,lat,lon,service:{mode:graph_node,node_id} or {mode:rf_point,receiver:<NodeProfile>,two_way:true}. [] explicitly empties inventory; omission preserves."
    )]
    pub facilities: Option<serde_json::Value>,
    #[schemars(description = "Mark facility inventory unavailable, distinct from [].")]
    pub clear_inventory: Option<bool>,
    #[schemars(
        description = "Replace named directed pairs; omission preserves other pairs. Empty optional strings clear channel/radio/provenance fields; clear_fields removes rate/latency overrides."
    )]
    pub links: Option<Vec<LinkAssumptionParam>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct LinkAssumptionParam {
    #[schemars(description = "Directed source node ID, name or shortname.")]
    pub source: String,
    #[schemars(
        description = "Directed target node ID, name or shortname; reverse links need a separate entry."
    )]
    pub target: String,
    #[schemars(
        description = "Authored contention channel label, not an RF frequency calculation; omission preserves, empty clears."
    )]
    pub channel_id: Option<String>,
    #[schemars(
        description = "Source radio label scoped to its node; endpoint sharing remains conservatively half duplex."
    )]
    pub radio_id_from: Option<String>,
    #[schemars(
        description = "Target radio label scoped to its node; unrelated radio0 labels do not collide."
    )]
    pub radio_id_to: Option<String>,
    #[schemars(
        description = "Assumed PHY rate in bit/s. Zero explicitly means unknown; omitted preserves."
    )]
    pub phy_rate_bps: Option<f64>,
    #[schemars(
        description = "Assumed/measured directed delay in ms. Zero is a genuine cost; omitted preserves."
    )]
    pub latency_ms: Option<f32>,
    #[schemars(
        description = "Origin of this assumed/measured delay, such as measurement date or planning assumption; empty clears."
    )]
    pub latency_provenance: Option<String>,
    #[schemars(
        description = "Fields to restore to fallback: phy_rate_bps, latency_ms, channel_id, radio_id_from, radio_id_to, latency_provenance."
    )]
    pub clear_fields: Option<Vec<String>>,
    #[schemars(description = "Remove this directed pair's assumptions, restoring all fallbacks.")]
    pub remove: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StartCoverageParams {
    #[schemars(
        description = "Replay the saved desktop coverage workspace: selected radios, test radio, direction, solver, coverage settings and land cover. Cannot be combined with explicit node, point, radio or solver inputs."
    )]
    pub use_saved_workspace: Option<bool>,
    #[schemars(description = "Session holding the transmitters.")]
    pub session_id: String,
    #[schemars(
        description = "Nodes to compute, by ID, name or shortname. Omit to use every enabled node \
                       in the session."
    )]
    pub nodes: Option<Vec<String>>,
    #[schemars(
        description = "Places to transmit from that are not nodes in the network: candidate sites, \
                       licensee addresses or hilltops. Compare locations without editing the network; \
                       combine freely with nodes. Omitted radio settings use the unassigned default \
                       node profile: 22 dBm TX, 2 dBi gain, 6 m above ground, 0 dB system loss, \
                       -100 dBm sensitivity and 125 kHz bandwidth with an inferred noise figure. \
                       No named session system is selected, and receiver overrides do not alter these defaults."
    )]
    pub points: Option<Vec<CoveragePointParam>>,
    #[schemars(
        description = "Hex radius in metres (1 to 5000). Defaults to 100. Halving it roughly \
                       quadruples the work; start at 100 or coarser."
    )]
    pub resolution_m: Option<f64>,
    #[schemars(
        description = "How far to evaluate around each node, in metres (500 to 500000). Defaults \
                       to 8000."
    )]
    pub range_m: Option<f64>,
    #[schemars(
        description = "Angular step of the radial sweep, in degrees (0.1 to 30). Defaults to 1. \
                       Coarser leaves gaps between rays at long range."
    )]
    pub angular_resolution_deg: Option<f64>,
    #[schemars(
        description = "Which way the signal travels. 'tx' (default, also called forward or \
                       transmit coverage) asks where these nodes can be HEARD — the downlink. \
                       'rx' (also called reverse coverage, receive coverage or uplink coverage) \
                       asks where these nodes can HEAR a receiver, which is the question that \
                       matters for a handheld talking back to a repeater. The two differ \
                       whenever the two ends have different power, gain or antenna height, which \
                       is almost always. 'two_way' evaluates both exact directions on CPU, \
                       takes the lower margin for each serving site, then selects owners; \
                       different strongest directional sites cannot form common service."
    )]
    pub direction: Option<String>,
    #[schemars(
        description = "How overlapping footprints combine: 'max_margin' (default, the best signal \
                       anywhere), 'best_unit' (which node serves each cell), 'redundancy' (how \
                       many nodes reach it), or 'unique' (coverage only these nodes provide)."
    )]
    pub merge_mode: Option<String>,
    #[schemars(
        description = "Run several merge modes in one job. Accepts max_margin, best_unit, redundancy, unique, or ['all']. Mutually exclusive with merge_mode. Returns one coverage_id per mode."
    )]
    pub merge_modes: Option<Vec<String>>,
    #[schemars(
        description = "For unique coverage, highlight only this selected node's exclusive cells, by ID, name or shortname. The other selected nodes are still compared."
    )]
    pub unique_target: Option<String>,
    #[schemars(
        description = "Coverage solver: radial_sweep (default) or vertex_grid (evaluate hex vertices directly for continuous fine-detail maps)."
    )]
    pub algorithm: Option<String>,
    #[schemars(
        description = "Opt into exact requested hex resolution for headless jobs. Maximum estimated node-cells across the job, up to 2000000, including overlap and multiple modes. Incompatible with include_cells. Without this, desktop-sized defaults apply."
    )]
    pub cell_budget: Option<usize>,
    #[schemars(
        description = "Receiver antenna height in metres above ground. Defaults to 1.5 m, a \
                       handheld. This strongly changes the predicted area, so set it to what the \
                       person actually has."
    )]
    pub receiver_antenna_height_m: Option<f64>,
    #[schemars(
        description = "Receiver antenna gain in dBi. Defaults to 0 dBi; system loss remains 2 dB."
    )]
    pub receiver_antenna_gain_dbi: Option<f64>,
    #[schemars(
        description = "Receiver transmit power in dBm, used for the uplink direction. Defaults to 22 dBm."
    )]
    pub receiver_tx_power_dbm: Option<f64>,
    #[schemars(
        description = "Proceed even when the run needs more decoded terrain than the cache budget \
                       allows. Off by default: the budget exists to stop a run exhausting memory."
    )]
    pub accept_terrain_budget: Option<bool>,
    #[schemars(
        description = "Return every cell as well as the summary. Off by default, because a run \
                       can produce 250000 cells. Use only when you need the raw map."
    )]
    pub include_cells: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SolveAntennaHeightParams {
    #[schemars(
        description = "Session holding the nodes. Required if either endpoint is a node name; \
                       also supplies the frequency and noise settings."
    )]
    pub session_id: Option<String>,
    #[schemars(description = "The transmitting end.")]
    pub from: EndpointParam,
    #[schemars(description = "The receiving end.")]
    pub to: EndpointParam,
    #[schemars(
        description = "Target fade margin in dB. Give this or aim_for_fresnel. A margin is \
                       usually the honest target: closing a link is not the same as making it \
                       reliable."
    )]
    pub target_margin_db: Option<f64>,
    #[schemars(
        description = "Set true to aim for 60% first-Fresnel-zone clearance instead of a margin, \
                       the usual rule for a path that behaves like line of sight."
    )]
    pub aim_for_fresnel: Option<bool>,
    #[schemars(
        description = "Which end may be raised: 'both_equal' (default, a matched pair), 'source', \
                       'target', or 'both_independent'."
    )]
    pub raise: Option<String>,
    #[schemars(
        description = "Ceiling on any proposed height in metres (1 to 1000). Defaults to 60. A \
                       solve that cannot reach the target below this reports failure rather than \
                       proposing a mast nobody will build."
    )]
    pub max_height_m: Option<f64>,
    #[schemars(
        description = "What the margin is measured against: 'noise_floor' (default) or \
                       'sensitivity'."
    )]
    pub reference: Option<String>,
    #[schemars(
        description = "Frequency in MHz; omission uses the session frequency, or 910.525 with no session."
    )]
    pub frequency_mhz: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CoverageIdParams {
    #[schemars(
        description = "Handle of a retained coverage result, returned by start_coverage as \
                       coverage_id."
    )]
    pub coverage_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportGisParams {
    #[schemars(description = "Session holding the network to export.")]
    pub session_id: String,
    #[schemars(
        description = "A coverage_id from start_coverage, to include its coverage. Required for \
                       geotiff, which is a coverage raster."
    )]
    pub coverage_id: Option<String>,
    #[schemars(
        description = "Directory to write into. Must sit inside an allowed directory. Created if missing."
    )]
    pub output_dir: String,
    #[schemars(
        description = "Stem for the written files; each format appends its own extension. A \
                       filename, not a path."
    )]
    pub base_filename: String,
    #[schemars(description = "Write KML, for Google Earth.")]
    pub kml: Option<bool>,
    #[schemars(description = "Write KMZ, a compressed KML.")]
    pub kmz: Option<bool>,
    #[schemars(description = "Write GeoJSON. The default when no format is named.")]
    pub geojson: Option<bool>,
    #[schemars(
        description = "Write a GeoTIFF coverage raster. Needs coverage_id; the vector formats do \
                       not carry a raster."
    )]
    pub geotiff: Option<bool>,
    #[schemars(
        description = "What a GeoTIFF stores per pixel: 'colors' (default, the map's own colour \
                       categories) or 'snr_db' (raw fade margin as 32-bit float)."
    )]
    pub geotiff_mode: Option<String>,
    #[schemars(
        description = "Export only these nodes and the links between them, by ID, name or \
                       shortname. Omit for the whole network."
    )]
    pub only_nodes: Option<Vec<String>>,
    #[schemars(description = "Replace files already at these paths. Off by default.")]
    pub overwrite: Option<bool>,
    #[schemars(
        description = "Also write the network's enabled vector layers: into the KML/KMZ, and as a \
                       _layers.geojson file beside the GeoJSON. Off by default."
    )]
    pub include_vector_layers: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportLinksCsvParams {
    #[schemars(description = "Session whose calculated links to write.")]
    pub session_id: String,
    #[schemars(
        description = "Path of the CSV to write (.csv). Must sit inside an allowed directory."
    )]
    pub path: String,
    #[schemars(description = "Replace an existing file. Off by default.")]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct LicensesInBoundsParams {
    #[serde(flatten)]
    #[schemars(description = "The area to search.")]
    pub area: AreaParam,
    #[schemars(
        description = "Include expired, cancelled and terminated licenses too. Off by default: a \
                       dead license is rarely a useful planning signal."
    )]
    pub include_inactive: Option<bool>,
    #[schemars(description = "Most licenses to return (1 to 500). Defaults to 100.")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FindCallsignParams {
    #[schemars(description = "The callsign to look up, for example W7ABC.")]
    pub callsign: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ChangeSettingsParams {
    #[schemars(
        with = "Option<serde_json::Value>",
        description = "Complete outdoor P.1812 settings: revision, delta_n_n_per_km, sea_level_refractivity_n, radio_climatic_zone (sea/coastal_land/inland), time_percent 1..50, location_percent 1..99, polarization, prediction_resolution_m; optional coast_distance_tx_km/coast_distance_rx_km. See describe_settings and scientific-models user reference."
    )]
    pub p1812_complete: Option<ridgecast_engine::engine::p1812_complete::P1812Settings>,
    #[schemars(
        description = "ITM point_to_point environment and loss non-exceedance percentiles (mdvar=12). Omit to retain current settings. Unspecified fields in this object use the legacy preset; not a field-reliability guarantee."
    )]
    pub itm: Option<ItmSettingsParam>,
    #[schemars(
        description = "Propagation model: 'itm' (Longley-Rice, the default and the only one the \
                       GPU path implements), 'p1812' (legacy inspired approximation), or 'itu_r_p1812_7_outdoor' (complete outdoor CPU, explicit settings required)."
    )]
    pub propagation_model: Option<String>,
    #[schemars(
        description = "Legacy approximation time field, normalized to fixed 50% median. Use p1812_complete.time_percent (1..50) for genuine time variability."
    )]
    pub p1812_time_percent: Option<f64>,
    #[schemars(
        description = "Use measured LiDAR surfaces where available, instead of categorical \
                       land-cover clutter heights."
    )]
    pub measured_surfaces_enabled: Option<bool>,
    /// LiDAR ground acceptance: conservative_v1 requires bounded classified
    /// support; legacy_minimum_return_v1 permits unclassified ground estimates.
    pub lidar_ground_policy: Option<String>,
    #[schemars(
        description = "Whether land-cover clutter obstructs predictions at all. Turning it off \
                       makes every result optimistic."
    )]
    pub land_cover_clutter_enabled: Option<bool>,
    #[schemars(
        description = "Clutter height overrides in metres, as [NLCD class code, height] pairs. \
                       For example [[42, 25]] sets evergreen forest to 25 m."
    )]
    pub clutter_heights_m: Option<Vec<Vec<f64>>>,
    #[schemars(description = "Stop or resume downloading terrain and other data.")]
    pub offline: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(default)]
// Fields the caller omits take the legacy ITM preset (see the `Default` impl below), not zero.
pub struct ItmSettingsParam {
    #[schemars(
        description = "Relative dielectric constant, finite and greater than 1; default 15."
    )]
    pub dielectric_constant: f64,
    #[schemars(description = "Ground conductivity in S/m, finite and positive; default 0.005.")]
    pub conductivity_s_per_m: f64,
    #[schemars(description = "Surface refractivity in N-units, 250..400; default 301.")]
    pub surface_refractivity_n: f64,
    #[schemars(
        with = "String",
        description = "equatorial, continental_subtropical, maritime_subtropical, desert, continental_temperate (default), maritime_temperate_land, or maritime_temperate_sea."
    )]
    pub climate: ridgecast_engine::engine::propagation::ItmClimate,
    #[schemars(with = "String", description = "horizontal or vertical (default).")]
    pub polarization: ridgecast_engine::engine::propagation::ItmPolarization,
    #[schemars(description = "Confidence percentile 1..99 percent, default 50.")]
    pub confidence_percent: f64,
    #[schemars(
        description = "Reliability percentile 1..99 percent, default 50. Separate from graph success probabilities."
    )]
    pub reliability_percent: f64,
}

impl Default for ItmSettingsParam {
    fn default() -> Self {
        let legacy = ridgecast_engine::engine::propagation::ItmSettings::default();
        Self {
            dielectric_constant: legacy.dielectric_constant,
            conductivity_s_per_m: legacy.conductivity_s_per_m,
            surface_refractivity_n: legacy.surface_refractivity_n,
            climate: legacy.climate,
            polarization: legacy.polarization,
            confidence_percent: legacy.confidence_percent,
            reliability_percent: legacy.reliability_percent,
        }
    }
}

impl From<ItmSettingsParam> for ridgecast_engine::engine::propagation::ItmSettings {
    fn from(value: ItmSettingsParam) -> Self {
        Self {
            dielectric_constant: value.dielectric_constant,
            conductivity_s_per_m: value.conductivity_s_per_m,
            surface_refractivity_n: value.surface_refractivity_n,
            climate: value.climate,
            polarization: value.polarization,
            confidence_percent: value.confidence_percent,
            reliability_percent: value.reliability_percent,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct UpsertSystemParams {
    #[schemars(description = "Session holding the profile.")]
    pub session_id: String,
    #[schemars(
        description = "Stable identifier. Reusing an existing one edits that profile, keeping \
                       whatever you do not name here."
    )]
    pub id: String,
    #[schemars(description = "Display name.")]
    pub name: Option<String>,
    #[schemars(description = "Transmit power in dBm.")]
    pub tx_power_dbm: Option<f64>,
    #[schemars(description = "Receive sensitivity in dBm.")]
    pub rx_sensitivity_dbm: Option<f64>,
    #[schemars(description = "Antenna gain in dBi.")]
    pub antenna_gain_dbi: Option<f64>,
    #[schemars(description = "Antenna height in metres (0 to 1000).")]
    pub antenna_height_m: Option<f64>,
    #[schemars(description = "Height reference: 'ground' or 'surface'.")]
    pub antenna_height_reference: Option<String>,
    #[schemars(description = "System loss in dB.")]
    pub system_loss_db: Option<f64>,
    #[schemars(
        description = "Aim the antenna at this bearing in degrees true, making it directional."
    )]
    pub antenna_azimuth_deg: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RemoveSystemParams {
    #[schemars(description = "Session holding the profile.")]
    pub session_id: String,
    #[schemars(description = "Identifier of the profile to remove.")]
    pub id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportRadioMobileParams {
    #[schemars(description = "Session to import into. Changed in memory only.")]
    pub session_id: String,
    #[schemars(
        description = "Path prefix of the Radio Mobile export (without an extension or ending with \
                       .csv). Must sit inside an allowed directory: the importer reads the \
                       matching .net and unit files beside it."
    )]
    pub path: String,
    #[schemars(
        description = "Groups to add the imported nodes to, by name. A name matching an existing \
                       group reuses it; any other creates a group."
    )]
    pub groups: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportCoverageParams {
    #[schemars(description = "A coverage_id from start_coverage.")]
    pub coverage_id: String,
    #[schemars(
        description = "Directory to write into. Must sit inside an allowed directory. Created if missing."
    )]
    pub output_dir: String,
    #[schemars(description = "Stem for the written files. A filename, not a path.")]
    pub base_filename: String,
    #[schemars(description = "Write GeoJSON polygons. On only when no format is named.")]
    pub geojson: Option<bool>,
    #[schemars(description = "Write a GeoTIFF raster with a world file beside it.")]
    pub geotiff: Option<bool>,
    #[schemars(
        description = "What a GeoTIFF stores per pixel: 'colors' (default) or 'snr_db' (retained fade margin as 32-bit floats)."
    )]
    pub geotiff_mode: Option<String>,
    #[schemars(
        description = "Write a finished map picture as PNG: title, basemap, coverage, site names, legend and scale bar. The best choice for sharing or for looking at the result."
    )]
    pub png: Option<bool>,
    #[schemars(description = "The same map picture as a smaller JPEG.")]
    pub jpeg: Option<bool>,
    #[schemars(description = "Write a KMZ for Google Earth.")]
    pub kmz: Option<bool>,
    #[schemars(
        description = "Write an interactive web page: pan and zoom, opacity, and a layer per site when the run used merge_mode best_unit or redundancy."
    )]
    pub html: Option<bool>,
    #[schemars(
        description = "Picture background: road (default), topographic, satellite or none. HTML uses OpenFreeMap streets. Offline mode and none disable basemaps in both. Tile providers learn the area shown."
    )]
    pub basemap: Option<String>,
    #[schemars(description = "Coverage opacity on the map formats, 0.1..1. Default 0.6.")]
    pub opacity: Option<f64>,
    #[schemars(description = "Longest image side in pixels, 512..8192. Default 2400.")]
    pub image_size: Option<u32>,
    #[schemars(description = "Heading for the map formats.")]
    pub title: Option<String>,
    #[schemars(
        description = "Draw solved links between the coverage sites. Run solve_links first."
    )]
    pub include_links: Option<bool>,
    #[schemars(
        description = "Site layers in HTML/KMZ: list names or IDs, use [] for combined coverage only, or ['*'] for all qualifying sites. Omit for the default layers in best_unit and redundancy."
    )]
    pub site_layers: Option<Vec<String>>,
    #[schemars(description = "Replace existing files. Off by default.")]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct DescribeLinksParams {
    #[schemars(description = "Session whose solved links to describe.")]
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FindCoverageGapsParams {
    #[schemars(
        description = "Optional imported polygon layer ID from the session. Starts a cancellable clipped area summary for two-way coverage. Omit bounds, centre and radius."
    )]
    pub area_layer_id: Option<String>,
    #[schemars(description = "Session holding the network.")]
    pub session_id: String,
    #[schemars(
        description = "A coverage_id from start_coverage. The coverage must span the area you \
                       are asking about; the part outside it is unknown, not uncovered, and is \
                       reported as such."
    )]
    pub coverage_id: String,
    #[serde(flatten)]
    #[schemars(
        description = "Rectangle alternative to area_layer_id. For a ZIP code, town or district, work out \
                       its extent yourself and pass it here: a bounding box over a non-rectangular \
                       boundary includes ground outside it, so say so when you report the result."
    )]
    pub area: AreaParam,
    #[schemars(
        description = "Fade margin in dB at or above which a cell counts as served. Defaults to \
                       the network's own 'fair' band, which is what its coverage map already \
                       calls usable."
    )]
    pub threshold_db: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FindNodesParams {
    #[schemars(description = "Session to search.")]
    pub session_id: String,
    #[schemars(
        description = "Match nodes whose name or shortname contains this text, ignoring case. \
                       Omit to match every node."
    )]
    pub name_contains: Option<String>,
    #[schemars(description = "Restrict to nodes inside this area.")]
    pub area: Option<BoundsParam>,
    #[schemars(description = "Most nodes to return. Defaults to 50.")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportCoverageGapsParams {
    #[schemars(description = "Session holding the network.")]
    pub session_id: String,
    #[schemars(description = "A coverage_id from start_coverage, spanning the area.")]
    pub coverage_id: String,
    #[serde(flatten)]
    #[schemars(description = "The service area to map gaps within.")]
    pub area: AreaParam,
    #[schemars(
        description = "Fade margin in dB at or above which a cell counts as served. Defaults to \
                       the network's own 'fair' band."
    )]
    pub threshold_db: Option<f64>,
    #[schemars(
        description = "Directory to write into. Must sit inside an allowed directory. Created if missing."
    )]
    pub output_dir: String,
    #[schemars(description = "Stem for the written files. A filename, not a path.")]
    pub base_filename: String,
    #[schemars(description = "Also write a GeoTIFF raster of the gap cells.")]
    pub geotiff: Option<bool>,
    #[schemars(description = "Replace existing files. Off by default.")]
    pub overwrite: Option<bool>,
}

/// A transmitter given as a location rather than as a node.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CoveragePointParam {
    #[schemars(
        description = "What to call this place in the results. A callsign or an address reads far better in a ranking than a coordinate pair."
    )]
    pub name: String,
    #[schemars(description = "Latitude in degrees.")]
    pub lat: f64,
    #[schemars(description = "Longitude in degrees.")]
    pub lon: f64,
    #[schemars(
        description = "Antenna height in metres above ground. Defaults to 6 m from the unassigned \
                       node profile. Set it to what the site would actually have."
    )]
    pub antenna_height_m: Option<f64>,
    #[schemars(
        description = "Transmit power in dBm. Defaults to 22 dBm from the unassigned node profile."
    )]
    pub tx_power_dbm: Option<f64>,
    #[schemars(
        description = "Antenna gain in dBi. Defaults to 2 dBi from the unassigned node profile."
    )]
    pub antenna_gain_dbi: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SaveCoverageArtifactParams {
    #[schemars(
        description = "Handle of a retained coverage result, returned by start_coverage as coverage_id."
    )]
    pub coverage_id: String,
    #[schemars(
        description = "Explicit .rccov destination path. Must sit inside an allowed directory; file \
                       I/O runs as a cancelable job."
    )]
    pub path: String,
    pub overwrite: Option<bool>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct LoadCoverageArtifactParams {
    #[schemars(description = "Path to a .rccov artifact. Must sit inside an allowed directory.")]
    pub path: String,
    /// Optional current session to bind; absent loads a historical standalone artifact.
    pub session_id: Option<String>,
    /// Optional retained start_coverage result from this same session. Supplies
    /// the independent policy for an ad hoc run instead of a saved workspace.
    pub expected_coverage_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct OfflineTaskParams {
    /// Task-tagged geometry, sampling/range/refinement and optional data dependencies.
    pub requirements: serde_json::Value,
    /// False/default checks disk only. True prepares selected bounded data online, then rechecks.
    pub prepare_online: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AtmosphericNoiseParams {
    pub session_id: String,
    #[schemars(
        description = "Explicitly enable the verified bundled offline P.372 atmospheric coefficient set, or disable to restore the legacy floor."
    )]
    pub enabled: bool,
    #[schemars(description = "Required calendar month 1..12 when enabled.")]
    pub month: Option<u8>,
    #[schemars(
        description = "Required UTC hour 0..23 when enabled. Each evaluated receiver supplies geographic coordinates."
    )]
    pub utc_hour: Option<u8>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelPlanParams {
    /// Open session handle.
    pub session_id: String,
    /// Integer channels_hz and/or sub_bands [{start_hz,end_hz,step_hz}].
    /// Optional radius_km, adjacent_hz, lock (radio IDs), tones
    /// (e.g. [{"Ctcss":1000},{"Dcs":23}]). No tones preserves existing access.
    pub pool: serde_json::Value,
    /// Apply to the in-memory network. Default false previews only.
    #[serde(default)]
    pub apply: bool,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OptimizeParams {
    /// Open project session.
    pub session_id: String,
    /// Optimization options. Use {} for the project extent. Optional polygon `[[lat,lon],...]`, inventory [{id,lat,lon}], configurations [{height_m,cost,azimuth_deg}], population, facilities [{lat,lon,weight}], exclusions [{id,vertices}], range_m, minimum_margin_db and constraints {max_sites,budget,spacing_m,max_hops,pin,ban}.
    pub request: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportSiteListParams {
    #[schemars(description = "Session to import into. Changed in memory only.")]
    pub session_id: String,
    #[schemars(
        description = "Path of the site list (.txt or .csv), one name,latitude,longitude row per \
                       line. Must sit inside an allowed directory."
    )]
    pub path: String,
    #[schemars(
        description = "Groups to add the imported nodes to, by name. A name matching an existing \
                       group reuses it; any other creates a group."
    )]
    pub groups: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportNodeSourcesParams {
    #[schemars(
        description = "A session whose system profiles, groups and frequency the new network \
                       starts with. Its nodes are not copied, and it is not changed."
    )]
    pub template_session_id: Option<String>,
    #[schemars(
        description = "Names of the configured sources to fetch. Omit for every enabled source."
    )]
    pub sources: Option<Vec<String>>,
    #[schemars(
        description = "Keep nodes in these region codes, comma separated, e.g. 'PNW'. Filters are \
                       combined with OR; with none, every node is kept."
    )]
    pub regions: Option<String>,
    #[schemars(description = "Keep nodes that name no region when regions is given.")]
    pub keep_regionless: Option<bool>,
    #[schemars(description = "Keep nodes inside this area.")]
    pub area: Option<AreaParam>,
    #[schemars(description = "With near_lon and radius_km, keep nodes near this point.")]
    pub near_lat: Option<f64>,
    #[schemars(description = "Longitude of the point for radius_km.")]
    pub near_lon: Option<f64>,
    #[schemars(description = "Distance from near_lat/near_lon to keep, in kilometres.")]
    pub radius_km: Option<f64>,
    #[schemars(
        description = "System ID or name for repeaters. Omit for the default radio; 'ignore' \
                       skips the role."
    )]
    pub repeater_system: Option<String>,
    #[schemars(description = "System for room servers. Omitted means skipped.")]
    pub room_system: Option<String>,
    #[schemars(description = "System for companion radios. Omitted means skipped.")]
    pub companion_system: Option<String>,
    #[schemars(description = "System for sensors. Omitted means skipped.")]
    pub sensor_system: Option<String>,
    #[schemars(
        description = "Download again even when a cached reply exists. Cached replies are \
                       otherwise used whatever their age."
    )]
    pub force_fetch: Option<bool>,
    #[schemars(description = "Frequency of the new network in MHz (1 to 6000).")]
    pub frequency_mhz: Option<f64>,
    #[schemars(
        description = "Groups to add the imported nodes to, by name. A name matching an existing \
                       group reuses it; any other creates a group."
    )]
    pub groups: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportVectorLayerParams {
    #[schemars(description = "Session to add the layer to. Changed in memory only.")]
    pub session_id: String,
    #[schemars(
        description = "Path of a .kml, .kmz, .geojson, .json or .gpx file inside an allowed \
                       directory."
    )]
    pub path: String,
    #[schemars(
        description = "Store the geometry inside the network file. Off by default: the network \
                       references the source file."
    )]
    pub embed: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportTerrainParams {
    #[schemars(
        description = "Path of a legacy SRTM .BIL tile named for its south-west corner, such as \
                       N47W123.BIL, inside an allowed directory."
    )]
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ImportAntennaPatternParams {
    #[schemars(description = "Session to change, in memory only.")]
    pub session_id: String,
    #[schemars(
        description = "Path of an antenna cut (.csv, .msi, .pln, .ant or .adf) inside an allowed \
                       directory."
    )]
    pub path: String,
    #[schemars(description = "Node to give the pattern to, by ID, name or shortname.")]
    pub node: Option<String>,
    #[schemars(
        description = "System profile to give the pattern to, by ID or name. Give this or node."
    )]
    pub system: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportChirpParams {
    #[schemars(description = "Session whose enabled repeaters to write.")]
    pub session_id: String,
    #[schemars(
        description = "Path of the CSV to write (.csv). Must sit inside an allowed directory."
    )]
    pub path: String,
    #[schemars(description = "Replace an existing file. Off by default.")]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportGeoJsonLinkParams {
    #[schemars(description = "Session holding the network.")]
    pub session_id: String,
    #[schemars(description = "Draw calculated links. On by default.")]
    pub include_links: Option<bool>,
    #[schemars(description = "A coverage_id from start_coverage, to draw its coverage.")]
    pub coverage_id: Option<String>,
    #[schemars(
        description = "Include only these nodes, by ID, name or shortname. Omit for every \
                       visible node."
    )]
    pub only_nodes: Option<Vec<String>>,
    #[schemars(
        description = "Write the link to this .txt file instead of returning it. The URL can be \
                       64 KiB long."
    )]
    pub path: Option<String>,
    #[schemars(description = "Replace an existing file at path. Off by default.")]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportProjectBundleParams {
    #[schemars(description = "Session holding the network to bundle.")]
    pub session_id: String,
    #[schemars(
        description = "Path of the bundle to write (.rcbundle), inside an allowed directory."
    )]
    pub path: String,
    #[schemars(description = "Keep nodes' inventory IDs. Off by default.")]
    pub include_inventory_ids: Option<bool>,
    #[schemars(description = "Replace an existing file. Off by default.")]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct OpenProjectBundleParams {
    #[schemars(description = "Path of a .rcbundle file inside an allowed directory.")]
    pub path: String,
    #[schemars(
        description = "Directory to extract into. It must not exist yet and must sit inside an \
                       allowed directory."
    )]
    pub destination_dir: String,
    #[schemars(
        description = "Also put the bundle's propagation, clutter and terrain model assumptions \
                       into force for this server process. Off by default, and they affect every \
                       open session."
    )]
    pub adopt_assumptions: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_risk_patch_preserves_omission_and_explicit_empty() {
        let omitted: UpdateNodeParams = serde_json::from_value(serde_json::json!({
            "session_id": "s", "node": "Relay"
        }))
        .unwrap();
        let clear: UpdateNodeParams = serde_json::from_value(serde_json::json!({
            "session_id": "s", "node": "Relay", "shared_risk_groups": []
        }))
        .unwrap();
        assert_eq!(omitted.to_patch().shared_risk_groups, None);
        assert_eq!(clear.to_patch().shared_risk_groups, Some(Vec::new()));
    }

    #[test]
    fn an_explicit_box_is_used_as_given() {
        let area = AreaParam {
            bounds: Some(BoundsParam {
                min_lat: 47.3,
                min_lon: -122.2,
                max_lat: 47.4,
                max_lon: -122.0,
            }),
            centre_lat: None,
            centre_lon: None,
            radius_m: None,
        };
        let bounds = area.resolve().unwrap();
        assert_eq!(bounds.min_lat, 47.3);
        assert_eq!(bounds.max_lon, -122.0);
    }

    #[test]
    fn a_centre_and_radius_becomes_a_box_around_that_point() {
        let area = AreaParam {
            bounds: None,
            centre_lat: Some(47.669),
            centre_lon: Some(-122.384),
            radius_m: Some(5_000.0),
        };
        let bounds = area.resolve().unwrap();
        let (lat, lon) = bounds.center();
        assert!((lat - 47.669).abs() < 1e-6);
        assert!((lon + 122.384).abs() < 1e-6);
    }

    #[test]
    fn an_under_specified_area_is_refused_rather_than_defaulted() {
        let area = AreaParam {
            bounds: None,
            centre_lat: Some(47.669),
            centre_lon: Some(-122.384),
            radius_m: None,
        };
        let error = area.resolve().unwrap_err();
        assert!(error.contains("radius_m"), "{error}");
    }

    #[test]
    fn an_absurdly_wide_radius_is_refused_with_a_reason() {
        let area = AreaParam {
            bounds: None,
            centre_lat: Some(47.669),
            centre_lon: Some(-122.384),
            radius_m: Some(900_000.0),
        };
        let error = area.resolve().unwrap_err();
        assert!(error.contains("terrain"), "{error}");
    }

    #[test]
    fn an_inverted_box_is_refused() {
        let area = AreaParam {
            bounds: Some(BoundsParam {
                min_lat: 47.4,
                min_lon: -122.0,
                max_lat: 47.3,
                max_lon: -122.2,
            }),
            centre_lat: None,
            centre_lon: None,
            radius_m: None,
        };
        assert!(area.resolve().is_err());
    }

    #[test]
    fn an_endpoint_needs_both_halves_of_a_coordinate() {
        let half = EndpointParam {
            node: None,
            lat: Some(47.5),
            lon: None,
        };
        assert!(half.coordinate().is_none());

        let whole = EndpointParam {
            node: None,
            lat: Some(47.5),
            lon: Some(-122.0),
        };
        assert_eq!(whole.coordinate(), Some((47.5, -122.0)));
    }

    #[test]
    fn a_node_param_carries_its_overrides_through() {
        let param = NewNodeParam {
            shared_risk_groups: None,
            name: "Phinney".to_string(),
            lat: 47.676,
            lon: -122.355,
            shortname: Some("PHR".to_string()),
            role: Some("repeater".to_string()),
            system: None,
            enabled: Some(true),
            is_backbone: Some(true),
            tx_power_dbm: Some(30.0),
            rx_sensitivity_dbm: None,
            antenna_gain_dbi: Some(6.0),
            antenna_height_m: Some(15.0),
            antenna_height_reference: Some("ground".to_string()),
            antenna_azimuth_deg: None,
            coverage_range_m: Some(20_000.0),
        };
        let converted: ridgecast_engine::headless::NewNode = param.into();
        assert_eq!(converted.name, "Phinney");
        assert_eq!(converted.tx_power_dbm, Some(30.0));
        assert_eq!(converted.antenna_height_m, Some(15.0));
        assert_eq!(converted.coverage_range_m, Some(20_000.0));
    }

    #[test]
    fn an_update_with_nothing_set_produces_an_empty_patch() {
        let params = UpdateNodeParams {
            shared_risk_groups: None,
            session_id: "s-1".to_string(),
            node: "Phinney".to_string(),
            name: None,
            lat: None,
            lon: None,
            role: None,
            system: None,
            enabled: None,
            is_backbone: None,
            tx_power_dbm: None,
            rx_sensitivity_dbm: None,
            antenna_gain_dbi: None,
            antenna_height_m: None,
            antenna_height_reference: None,
            antenna_azimuth_deg: None,
            coverage_range_m: None,
        };
        // The headless layer refuses an empty patch; this just confirms nothing
        // is invented on the way through.
        let patch = params.to_patch();
        assert!(patch.name.is_none());
        assert!(patch.lat.is_none());
        assert!(patch.antenna_height_m.is_none());
    }
}
