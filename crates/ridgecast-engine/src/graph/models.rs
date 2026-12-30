//! Data models for the graph and mesh network representation.
//!
//! This module contains the foundational structures used to represent
//! physical and logical nodes (e.g., radios) and the RF links between them.

pub use super::antenna_pattern::{
    MeasuredAntennaPattern, VerticalAntennaResponse, ray_elevation_deg,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

/// Versioned identity of the built-in template, independent of its display name.
pub const POCKET_NODE_SYSTEM_ID: &str = "ridgecast.builtin.pocket-node.v1";
/// Noise-equivalent bandwidth given to newly created systems. Older files that omit the field keep
/// [`default_noise_equivalent_bandwidth_hz`] (125 kHz) instead.
pub const NEW_SYSTEM_BANDWIDTH_HZ: f64 = 62_500.0;

/// Default front-to-back ratio applied when an antenna is first made directional.
/// 20 dB is representative of a small Yagi.
pub const DEFAULT_FRONT_TO_BACK_DB: f64 = 20.0;

fn default_front_to_back_db() -> f64 {
    DEFAULT_FRONT_TO_BACK_DB
}

/// Beamwidth product of a real antenna, in square degrees.
///
/// Directivity and the two half-power beamwidths are tied together by
/// `D ~= K / (theta_az * theta_el)`. K is 41253 for a lossless pattern that
/// radiates nothing outside the main lobe; 32400 is the figure normally used
/// for real antennas, where some power escapes into sidelobes. RidgeCast stores
/// rated gain in dBi, which already carries the antenna's efficiency, so the
/// practical constant is the right one here.
pub const BEAMWIDTH_PRODUCT_SQ_DEG: f64 = 32_400.0;

/// Difference between two headings in degrees, wrapped to the range -180..=180.
/// Positive means `from_deg` is clockwise of `to_deg`.
pub fn signed_angle_delta_deg(from_deg: f64, to_deg: f64) -> f64 {
    let delta = (from_deg - to_deg).rem_euclid(360.0);
    if delta > 180.0 { delta - 360.0 } else { delta }
}

/// The -3 dB ("half-power") beam an antenna's stored parameters imply.
///
/// RidgeCast never stores a beamwidth. An antenna is described by its rated
/// gain, an optional boresight azimuth with a front-to-back ratio, and a tilt,
/// so the beam is derived from all of those and moves whenever any of them
/// changes. See [`ResolvedNodeProfile::beam`] for how each width is arrived at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AntennaBeam {
    /// Boresight heading in degrees true. Only meaningful when `directional`.
    pub azimuth_deg: f64,
    /// Boresight tilt in degrees, positive above the horizon.
    pub tilt_deg: f64,
    /// Whether the antenna has a boresight at all.
    pub directional: bool,
    /// Full width of the -3 dB beam in azimuth. 360 degrees whenever the
    /// pattern never falls 3 dB below the boresight, which includes every omni.
    pub azimuth_beamwidth_deg: f64,
    /// Full width of the -3 dB beam in elevation, or `None` when the rated gain
    /// is too low to imply a beam narrower than the whole sky.
    pub elevation_beamwidth_deg: Option<f64>,
}

impl AntennaBeam {
    /// Whether the beam is narrower than the full circle in azimuth.
    pub fn has_azimuth_beam(&self) -> bool {
        self.directional && self.azimuth_beamwidth_deg < 360.0
    }

    /// Signed angle from the boresight to `bearing_deg`, wrapped to +/-180.
    /// Positive is clockwise of the boresight.
    pub fn azimuth_off_axis_deg(&self, bearing_deg: f64) -> f64 {
        signed_angle_delta_deg(bearing_deg, self.azimuth_deg)
    }

    /// Signed angle from the boresight to a ray at `elevation_deg` above the
    /// horizon. Positive means the ray runs above the boresight.
    pub fn elevation_off_axis_deg(&self, elevation_deg: f64) -> f64 {
        elevation_deg - self.tilt_deg
    }

    /// Whether `bearing_deg` falls inside the -3 dB beam in azimuth. Always
    /// true for an antenna with no azimuth beam.
    pub fn covers_azimuth(&self, bearing_deg: f64) -> bool {
        !self.has_azimuth_beam()
            || self.azimuth_off_axis_deg(bearing_deg).abs() <= self.azimuth_beamwidth_deg / 2.0
    }

    /// Whether a ray at `elevation_deg` falls inside the -3 dB beam in
    /// elevation. Always true when the gain implies no elevation beam.
    pub fn covers_elevation(&self, elevation_deg: f64) -> bool {
        self.elevation_beamwidth_deg
            .is_none_or(|width| self.elevation_off_axis_deg(elevation_deg).abs() <= width / 2.0)
    }
}

/// What a configured antenna height is measured from.
///
/// The distinction only matters where something stands on the ground. A radio
/// bolted a meter above a roof is at a known height above *that roof*; its
/// height above bare earth is whatever the building happens to be, which the
/// user usually does not know and should not have to enter.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HeightReference {
    /// Above bare earth (the DEM). The historical meaning of AGL, and still
    /// the right choice for a mast standing in the open.
    #[default]
    Ground,
    /// Above the measured surface (the DSM): a rooftop, a canopy, or bare
    /// ground where nothing stands. Only as good as the surface data — with
    /// LiDAR disabled or unavailable this falls back to the categorical
    /// land-cover clutter height for the location.
    Surface,
}

impl HeightReference {
    pub const ALL: [Self; 2] = [Self::Ground, Self::Surface];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Ground => "Above ground (DEM)",
            Self::Surface => "Above surface (LiDAR/clutter)",
        }
    }

    /// Short suffix for compact readouts such as the node list.
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Ground => "AGL",
            Self::Surface => "AGS",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Ground => {
                "Measure from the selected terrain elevation. Some sources include trees or buildings; check the source before adding a rooftop's height."
            }
            Self::Surface => {
                "Enter the antenna height above the modeled roof, canopy, or ground. Where LiDAR is unavailable, the estimate can come from land cover."
            }
        }
    }
}

/// Signed measured-minus-predicted bias for a transmitting system.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "f64")]
pub struct CalibrationDb(pub(crate) f64);

impl TryFrom<f64> for CalibrationDb {
    type Error = &'static str;
    fn try_from(db: f64) -> Result<Self, Self::Error> {
        if (-60.0..=60.).contains(&db) {
            Ok(Self(db))
        } else {
            Err("Calibration must be finite and within +/-60 dB.")
        }
    }
}

impl CalibrationDb {
    pub fn value(self) -> f64 {
        self.0
    }
}

/// Represents a shared system profile that multiple nodes can inherit RF properties from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemProfile {
    /// Empirical outgoing signal correction. Never included in regulatory EIRP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationDb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeater: Option<super::repeater::Repeater>,
    /// Optional transmitter timing. Propagation and receiver noise use their
    /// own frequency and bandwidth settings.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::lora::deserialize_optional"
    )]
    pub lora: Option<super::lora::LoRaPhy>,
    #[serde(default)]
    pub antenna_vertical_response: Option<VerticalAntennaResponse>,
    #[serde(default)]
    pub antenna_pattern: Option<Arc<MeasuredAntennaPattern>>,
    pub id: String,
    pub name: String,
    pub tx_power_dbm: f64,
    pub rx_sensitivity_dbm: f64,
    /// Conventional receiver noise figure. `None` is the backward-compatible
    /// migration state: derive a figure that makes the old sensitivity equal
    /// the receiver-reference floor in the configured bandwidth.
    #[serde(default)]
    pub receiver_noise_figure_db: Option<f64>,
    #[serde(default = "default_noise_equivalent_bandwidth_hz")]
    pub noise_equivalent_bandwidth_hz: f64,
    /// Stable identifier used to decide whether a field noise measurement was
    /// made with the same receiver, antenna and feed-line setup.
    #[serde(default)]
    pub equipment_configuration_id: String,
    pub antenna_gain_dbi: f64,
    pub antenna_height_agl: f64,
    /// What `antenna_height_agl` is measured from. Older files omit this and
    /// load as [`HeightReference::Ground`], preserving their original meaning.
    #[serde(default)]
    pub antenna_height_reference: HeightReference,
    pub system_loss_db: f64,

    /// When false the antenna radiates `antenna_gain_dbi` at every bearing.
    /// When true that gain only applies along `antenna_azimuth_deg` and tapers
    /// off toward the back of the antenna.
    #[serde(default)]
    pub antenna_directional: bool,
    /// Boresight heading in degrees relative to True North (0-360). Only
    /// meaningful while `antenna_directional` is set.
    #[serde(default)]
    pub antenna_azimuth_deg: f64,
    /// ID of a node this antenna stays aimed at. When set, the azimuth is
    /// recomputed from the geometry of each node using this system, so
    /// `antenna_azimuth_deg` is ignored.
    #[serde(default)]
    pub antenna_azimuth_target_id: Option<NodeId>,
    /// How far the gain drops from the boresight to directly behind the
    /// antenna, in dB.
    #[serde(default = "default_front_to_back_db")]
    pub antenna_front_to_back_db: f64,
}

impl SystemProfile {
    pub fn pocket_node() -> Self {
        Self {
            id: POCKET_NODE_SYSTEM_ID.into(),
            name: "Pocket Node".into(),
            antenna_gain_dbi: 0.0,
            antenna_height_agl: 1.0,
            ..Self::default()
        }
    }

    /// Shared templates remain available without inserting them into a network.
    pub fn builtin_catalog() -> &'static [Self] {
        static CATALOG: OnceLock<Vec<SystemProfile>> = OnceLock::new();
        CATALOG.get_or_init(Self::starter_set).as_slice()
    }

    pub fn builtin_by_id(id: &str) -> Option<&'static Self> {
        Self::builtin_catalog()
            .iter()
            .find(|system| system.id == id)
    }

    /// Historical fallback for unassigned nodes and references in old files.
    pub fn legacy_default() -> Self {
        Self {
            noise_equivalent_bandwidth_hz: default_noise_equivalent_bandwidth_hz(),
            ..Self::default()
        }
    }

    /// Compact summary with the antenna height in meters first, e.g. `6m/20'`.
    pub fn short_string(&self) -> String {
        self.short_string_with(false)
    }

    /// Compact summary showing the antenna height in both units. The reader's
    /// preferred unit leads: feet first (`20'/6m`) when `feet_first`.
    pub fn short_string_with(&self, feet_first: bool) -> String {
        let ft = (self.antenna_height_agl * 3.28084).round() as i32;
        let m = self.antenna_height_agl.round() as i32;
        let dbm = self.tx_power_dbm.round() as i32;
        let dbi = self.antenna_gain_dbi.round() as i32;

        let height = if feet_first {
            format!("{ft}'/{m}m")
        } else {
            format!("{m}m/{ft}'")
        };
        let mut params = format!("{}dBm, {}dBi@{}", dbm, dbi, height);
        if self.antenna_directional {
            params.push_str(", directional");
        }
        if self.name.is_empty() {
            params
        } else {
            format!("{} ({})", self.name, params)
        }
    }

    /// The system profiles a brand-new network starts with. Basic remains first
    /// and Pocket Node is appended to the historical starter order.
    ///
    /// Basic keeps the historical fallback identity and installation values;
    /// newly created profiles use the new bandwidth, while missing-system node
    /// resolution uses [`Self::legacy_default()`].
    pub fn starter_set() -> Vec<Self> {
        vec![
            Self {
                name: String::from("Basic - Single-Story"),
                ..Self::default()
            },
            Self {
                id: String::from("Moderate - Second Story"),
                name: String::from("Moderate - Second Story"),
                tx_power_dbm: 28.0,
                antenna_gain_dbi: 5.0,
                antenna_height_agl: 8.0,
                ..Self::default()
            },
            Self {
                id: String::from("Tower"),
                name: String::from("Tower"),
                tx_power_dbm: 30.0,
                antenna_gain_dbi: 8.0,
                antenna_height_agl: 33.0,
                ..Self::default()
            },
            Self::pocket_node(),
        ]
    }
}

impl Default for SystemProfile {
    fn default() -> Self {
        Self {
            repeater: None,
            calibration: None,
            lora: None,
            antenna_vertical_response: None,
            antenna_pattern: None,
            id: String::from("Default System"),
            name: String::new(), // Defaults to empty so short_string is just the params
            tx_power_dbm: 22.0,  // 0.15W
            rx_sensitivity_dbm: -100.0, // Typical sensitivity floor
            // Preserve the historical -100 dBm floor by deriving the legacy
            // equivalent NF until the user supplies an explicit value.
            receiver_noise_figure_db: None,
            noise_equivalent_bandwidth_hz: NEW_SYSTEM_BANDWIDTH_HZ,
            equipment_configuration_id: String::new(),
            antenna_gain_dbi: 2.0,   // 2 dBi antenna
            antenna_height_agl: 6.0, // 6m height
            antenna_height_reference: HeightReference::Ground,
            system_loss_db: 0.0,        // 0 dB loss
            antenna_directional: false, // Omnidirectional unless the user says otherwise
            antenna_azimuth_deg: 0.0,
            antenna_azimuth_target_id: None,
            antenna_front_to_back_db: DEFAULT_FRONT_TO_BACK_DB,
        }
    }
}

/// Which distance units to draw on range circles in the viewport.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RangeCircleDistanceLabels {
    #[default]
    None,
    Metric,
    #[serde(alias = "us_customary")]
    Customary,
    Both,
}

impl RangeCircleDistanceLabels {
    pub const ALL: [Self; 4] = [Self::None, Self::Metric, Self::Customary, Self::Both];

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Metric => "Metric",
            Self::Customary => "US Customary",
            Self::Both => "Both",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::None => "Do not draw distance labels on range circles in the viewport.",
            Self::Metric => "Draw distance labels in kilometers (e.g. 5 km).",
            Self::Customary => "Draw distance labels in US customary units (e.g. 3.11 mi).",
            Self::Both => {
                "Draw distance labels in both metric and customary units (e.g. 5 km (3.11 mi))."
            }
        }
    }

    /// Formats a distance in meters according to this label mode.
    /// Returns `None` if this mode is `None`.
    pub fn format_distance(self, distance_m: f64) -> Option<String> {
        self.format_distance_in(distance_m, false)
    }

    /// Like [`Self::format_distance`]; `Both` leads with miles when `customary_first`.
    pub fn format_distance_in(self, distance_m: f64, customary_first: bool) -> Option<String> {
        let km = distance_m / 1000.0;
        let mi = distance_m * 0.000_621_371_192_237_334;
        let km_str = if (km - km.round()).abs() < 0.005 {
            format!("{:.0} km", km.round())
        } else if (km * 10.0 - (km * 10.0).round()).abs() < 0.05 {
            format!("{:.1} km", km)
        } else {
            format!("{:.2} km", km)
        };
        let mi_str = if (mi - mi.round()).abs() < 0.005 {
            format!("{:.0} mi", mi.round())
        } else if (mi * 10.0 - (mi * 10.0).round()).abs() < 0.05 {
            format!("{:.1} mi", mi)
        } else {
            format!("{:.2} mi", mi)
        };

        match self {
            Self::None => None,
            Self::Metric => Some(km_str),
            Self::Customary => Some(mi_str),
            Self::Both if customary_first => Some(format!("{mi_str} ({km_str})")),
            Self::Both => Some(format!("{km_str} ({mi_str})")),
        }
    }
}

/// Default outline color for range circles: dark charcoal with 200 alpha.
pub fn default_range_circle_outline_color() -> [u8; 4] {
    [30, 30, 30, 200]
}

/// Default line width in pixels for range circle strokes.
pub fn default_range_circle_line_width() -> f32 {
    1.5
}

/// Default outline stroke width in pixels for range circles.
pub fn default_range_circle_outline_width() -> f32 {
    3.0
}

/// Default text size in points for range circle distance readouts.
pub fn default_range_circle_text_size() -> f32 {
    11.0
}

fn deserialize_range_circle_outline_color<'de, D>(deserializer: D) -> Result<[u8; 4], D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<[u8; 4]>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(default_range_circle_outline_color))
}

/// Per-node range circle display configuration.
///
/// When present on a [`NodeProfile`], concentric circles are drawn on the map
/// at `spacing_m` intervals up to `max_distance_m`, using `color` as the fill
/// and `outline_color` for the contrasting outline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RangeCirclesConfig {
    /// Distance between concentric circles in meters.
    pub spacing_m: f64,
    /// Maximum radius for the outermost circle, in meters.
    pub max_distance_m: f64,
    /// Fill color as `[r, g, b, a]` in sRGB 0–255 range.
    pub color: [u8; 4],
    /// Outline color as `[r, g, b, a]` in sRGB 0–255 range.
    #[serde(
        default = "default_range_circle_outline_color",
        deserialize_with = "deserialize_range_circle_outline_color"
    )]
    pub outline_color: [u8; 4],
    /// Viewport distance readout format for circles.
    #[serde(default)]
    pub distance_labels: RangeCircleDistanceLabels,
    /// Line width in pixels for circle strokes.
    #[serde(default = "default_range_circle_line_width")]
    pub line_width: f32,
    /// Outline stroke width in pixels.
    #[serde(default = "default_range_circle_outline_width")]
    pub outline_width: f32,
    /// Text size in points for viewport distance readouts.
    #[serde(default = "default_range_circle_text_size")]
    pub text_size: f32,
}

impl Default for RangeCirclesConfig {
    fn default() -> Self {
        Self {
            spacing_m: 5000.0,
            max_distance_m: 20000.0,
            color: [0, 120, 215, 80],
            outline_color: default_range_circle_outline_color(),
            distance_labels: RangeCircleDistanceLabels::None,
            line_width: default_range_circle_line_width(),
            outline_width: default_range_circle_outline_width(),
            text_size: default_range_circle_text_size(),
        }
    }
}

fn deserialize_flexible_coord<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct FlexibleCoordVisitor;

    impl<'de> serde::de::Visitor<'de> for FlexibleCoordVisitor {
        type Value = f64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a floating point number or string representing a coordinate")
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value)
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value as f64)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value as f64)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            value
                .trim()
                .parse::<f64>()
                .map_err(serde::de::Error::custom)
        }
    }

    deserializer.deserialize_any(FlexibleCoordVisitor)
}

pub type NodeId = u32;

/// User-defined group that nodes can belong to for filtering, batch controls,
/// collapsible organization, and visual color badges.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeGroup {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 4]>,
}

impl NodeGroup {
    /// Default swatch palette cycled for newly created groups.
    pub const DEFAULT_COLORS: [[u8; 4]; 8] = [
        [59, 130, 246, 255],
        [16, 185, 129, 255],
        [245, 158, 11, 255],
        [168, 85, 247, 255],
        [236, 72, 153, 255],
        [6, 182, 212, 255],
        [249, 115, 22, 255],
        [132, 204, 22, 255],
    ];

    /// Builds a filesystem/config-safe lowercase slug identifier from `name`.
    pub fn slug_id(name: &str) -> String {
        let mut slug = String::new();
        let mut prev_underscore = false;
        for ch in name.trim().chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                prev_underscore = false;
            } else if !prev_underscore && !slug.is_empty() {
                slug.push('_');
                prev_underscore = true;
            }
        }
        while slug.ends_with('_') {
            slug.pop();
        }
        if slug.is_empty() {
            "group".to_string()
        } else {
            slug
        }
    }
}

/// Target group assignment configured by the user for a bulk import or merge operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportGroupTarget {
    /// Existing group IDs to assign to every resulting node.
    pub group_ids: Vec<String>,
    /// Optional new group name(s) (semicolon-separated for multiple) to create and assign.
    pub new_group_name: String,
}

impl ImportGroupTarget {
    /// Returns true when neither existing groups nor a new group name are configured.
    pub fn is_empty(&self) -> bool {
        self.group_ids.is_empty()
            && self
                .new_group_name
                .split(';')
                .all(|name| name.trim().is_empty())
    }

    /// Clears both existing group IDs and the new group draft name.
    pub fn clear(&mut self) {
        self.group_ids.clear();
        self.new_group_name.clear();
    }
}

/// Represents a single radio node in the mesh network.
/// Contains geographical coordinates and optional overrides for RF characteristics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NodeProfile {
    /// Local inventory identity. Only top-level project nodes persist this.
    #[serde(default, skip_serializing)]
    pub external_key: Option<super::inventory::ExternalKey>,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    /// One transceiver per graph vertex. A site key groups its independent radios.
    #[serde(default, skip_serializing_if = "super::radio::Radio::is_default")]
    pub radio: super::radio::Radio,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeater: Option<super::repeater::Repeater>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning_origin: Option<crate::engine::site_assumptions::NodePlanningOrigin>,
    #[serde(default)]
    pub antenna_vertical_response: Option<VerticalAntennaResponse>,
    #[serde(default)]
    pub antenna_pattern: Option<Arc<MeasuredAntennaPattern>>,
    /// Unique identifier for the node.
    pub id: NodeId,
    /// Human-readable name for the node.
    #[serde(default)]
    pub name: String,
    /// Short name for the UI (max 10 chars).
    #[serde(default)]
    pub shortname: Option<String>,
    /// User-defined site information, keyed by attribute name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    /// Latitude coordinate in decimal degrees.
    #[serde(deserialize_with = "deserialize_flexible_coord")]
    pub lat: f64,
    /// Longitude coordinate in decimal degrees.
    #[serde(deserialize_with = "deserialize_flexible_coord")]
    pub lon: f64,

    /// Type of node in the network (Repeater, User, or Marker)
    #[serde(default)]
    pub node_type: NodeType,

    /// Icon to display if node_type == NodeType::Marker
    #[serde(default)]
    pub marker_icon: Option<MarkerIcon>,

    /// Whether this node is included in link calculations.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Whether this node is visible on the map.
    #[serde(default)]
    pub hidden: bool,

    /// Optional assigned System profile ID.
    #[serde(default)]
    pub system_id: Option<String>,

    /// Whether the user considers this node part of the intended backbone: a
    /// network root, gateway, or hub. Network analysis measures reachability
    /// relative to this set rather than to an arbitrary component.
    #[serde(default)]
    pub is_backbone: bool,
    /// Failure domains this node belongs to, as arbitrary stable IDs such as
    /// `tower:beacon-tower` or `power:seattle-feed-2`. Two routes through
    /// different nodes are only independent if they share no risk group.
    #[serde(default)]
    pub shared_risk_groups: Vec<String>,
    /// User-defined organizational groups this node belongs to (by group ID).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,

    // RF Parameter Overrides
    pub tx_power_dbm: Option<f64>,
    pub rx_sensitivity_dbm: Option<f64>,
    #[serde(default)]
    pub receiver_noise_figure_db: Option<f64>,
    #[serde(default)]
    pub noise_equivalent_bandwidth_hz: Option<f64>,
    #[serde(default)]
    pub equipment_configuration_id: Option<String>,
    #[serde(default)]
    pub noise_floor_mode: crate::engine::ambient_noise::NoiseFloorMode,
    #[serde(default)]
    pub measured_noise_floors: Vec<crate::engine::ambient_noise::MeasuredNoiseFloor>,
    pub antenna_gain_dbi: Option<f64>,
    pub antenna_height_agl: Option<f64>,
    /// Override for what the antenna height is measured from. `None` inherits
    /// the system's reference.
    #[serde(default)]
    pub antenna_height_reference: Option<HeightReference>,
    pub system_loss_db: Option<f64>,

    /// Override for the antenna pattern: `Some(true)` for a directional
    /// antenna, `Some(false)` for an omni, `None` to inherit the system.
    #[serde(default)]
    pub antenna_directional: Option<bool>,
    /// Direction the antenna is pointing, in degrees relative to True North
    /// (0-360). `None` inherits the system's azimuth.
    #[serde(default)]
    pub antenna_azimuth_deg: Option<f64>,
    /// ID of a node this antenna stays aimed at. When set, the azimuth is
    /// recomputed from the two nodes' positions instead of being read from
    /// `antenna_azimuth_deg`. Takes precedence over the system's own lock.
    #[serde(default)]
    pub antenna_azimuth_target_id: Option<NodeId>,
    /// Override for the front-to-back ratio in dB. `None` inherits the system.
    #[serde(default)]
    pub antenna_front_to_back_db: Option<f64>,
    /// Mechanical or electrical tilt of the antenna in degrees.
    #[serde(default)]
    pub antenna_elevation_deg: f64,

    /// Optional override for the maximum range of basic coverage calculations,
    /// in meters. `None` means the app-wide default range is used.
    #[serde(default, deserialize_with = "deserialize_coverage_range")]
    pub coverage_range_m: Option<f64>,
    /// Resolution (step size) for coverage maps/calculations in meters.
    #[serde(default = "default_coverage_resolution")]
    pub coverage_resolution_m: f64,
    /// Angular resolution for radial sweep coverage maps in degrees.
    #[serde(default = "default_angular_resolution")]
    pub coverage_angular_resolution_deg: f64,

    /// Optional range-circle display settings.  `None` means no range circles
    /// are drawn for this node.
    #[serde(default)]
    pub range_circles: Option<RangeCirclesConfig>,
}

fn default_angular_resolution() -> f64 {
    1.0
}
/// Missing fields in historical saved profiles retain their original bandwidth.
pub fn default_noise_equivalent_bandwidth_hz() -> f64 {
    125_000.0
}
/// Older networks stored the per-node range as a bare number, where a
/// non-positive value was the sentinel for "no override". Map that sentinel
/// onto `None` so legacy files keep their original meaning; an explicit
/// positive value stays an active override.
fn deserialize_coverage_range<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<f64>::deserialize(deserializer)?;
    Ok(raw.filter(|range| *range > 0.0))
}
fn default_coverage_resolution() -> f64 {
    50.0
}
fn default_true() -> bool {
    true
}

impl NodeProfile {
    /// Returns true if any field affecting RF propagation or coverage has changed.
    pub fn rf_properties_changed(&self, other: &Self) -> bool {
        self.lat != other.lat
            || self.lon != other.lon
            || self.node_type != other.node_type
            || self.enabled != other.enabled
            || self.hidden != other.hidden
            || self.radio != other.radio
            || self.system_id != other.system_id
            || self.tx_power_dbm != other.tx_power_dbm
            || self.rx_sensitivity_dbm != other.rx_sensitivity_dbm
            || self.receiver_noise_figure_db != other.receiver_noise_figure_db
            || self.noise_equivalent_bandwidth_hz != other.noise_equivalent_bandwidth_hz
            || self.equipment_configuration_id != other.equipment_configuration_id
            || self.noise_floor_mode != other.noise_floor_mode
            || self.measured_noise_floors != other.measured_noise_floors
            || self.antenna_gain_dbi != other.antenna_gain_dbi
            || self.antenna_height_agl != other.antenna_height_agl
            || self.antenna_height_reference != other.antenna_height_reference
            || self.system_loss_db != other.system_loss_db
            || self.antenna_directional != other.antenna_directional
            || self.antenna_azimuth_deg != other.antenna_azimuth_deg
            || self.antenna_azimuth_target_id != other.antenna_azimuth_target_id
            || self.antenna_front_to_back_db != other.antenna_front_to_back_db
            || self.antenna_elevation_deg != other.antenna_elevation_deg
            || self.antenna_vertical_response != other.antenna_vertical_response
            || self.antenna_pattern != other.antenna_pattern
            || self.coverage_range_m != other.coverage_range_m
            || self.coverage_resolution_m != other.coverage_resolution_m
            || self.coverage_angular_resolution_deg != other.coverage_angular_resolution_deg
    }

    /// Returns true when the node belongs to `group_id`.
    pub fn in_group(&self, group_id: &str) -> bool {
        self.groups.iter().any(|group| group == group_id)
    }

    /// Adds `group_id` to this node's groups, keeping them sorted and deduplicated.
    /// Returns `true` if a new membership was added.
    pub fn add_group(&mut self, group_id: impl Into<String>) -> bool {
        let trimmed = group_id.into();
        let trimmed = trimmed.trim();
        if trimmed.is_empty() || self.in_group(trimmed) {
            return false;
        }
        self.groups.push(trimmed.to_string());
        self.groups.sort();
        self.groups.dedup();
        true
    }

    /// Removes `group_id` from this node's groups. Returns `true` if present.
    pub fn remove_group(&mut self, group_id: &str) -> bool {
        let before = self.groups.len();
        self.groups.retain(|group| group != group_id);
        self.groups.len() != before
    }

    /// Trims, removes empty entries, sorts, and deduplicates `self.groups`.
    pub fn normalize_groups(&mut self) {
        self.groups.retain_mut(|entry| {
            let trimmed = entry.trim().to_string();
            *entry = trimmed;
            !entry.is_empty()
        });
        self.groups.sort();
        self.groups.dedup();
    }
}

impl Default for NodeProfile {
    /// Provides sensible default values for a generic RF node with no system assigned.
    fn default() -> Self {
        Self {
            external_key: None,
            extensions: Default::default(),
            planning_origin: None,
            radio: Default::default(),
            repeater: None,
            antenna_vertical_response: None,
            antenna_pattern: None,
            id: 0,
            name: String::new(),
            shortname: None,
            attributes: BTreeMap::new(),
            lat: 0.0,
            lon: 0.0,
            node_type: NodeType::Repeater,
            marker_icon: None,
            enabled: true,
            hidden: false,
            system_id: None,
            is_backbone: false,
            shared_risk_groups: Vec::new(),
            groups: Vec::new(),
            tx_power_dbm: None,
            rx_sensitivity_dbm: None,
            receiver_noise_figure_db: None,
            noise_equivalent_bandwidth_hz: None,
            equipment_configuration_id: None,
            noise_floor_mode: Default::default(),
            measured_noise_floors: Vec::new(),
            antenna_gain_dbi: None,
            antenna_height_agl: None,
            antenna_height_reference: None,
            system_loss_db: None,
            antenna_directional: None,
            antenna_azimuth_deg: None,
            antenna_azimuth_target_id: None,
            antenna_front_to_back_db: None,
            antenna_elevation_deg: 0.0,
            coverage_range_m: None,
            coverage_resolution_m: 50.0,
            coverage_angular_resolution_deg: 1.0,
            range_circles: None,
        }
    }
}

#[cfg(test)]
#[test]
fn node_custom_attributes_round_trip_in_json_and_yaml() {
    let legacy = r#"{"id":1,"lat":45.8,"lon":-120.3}"#;
    let mut node: NodeProfile = serde_json::from_str(legacy).unwrap();
    assert!(node.attributes.is_empty());
    assert!(
        serde_json::to_value(&node)
            .unwrap()
            .get("attributes")
            .is_none()
    );

    let before = node.clone();
    node.attributes
        .insert("Point of contact".into(), "Morgan Lee, Facilities".into());
    assert!(!node.rf_properties_changed(&before));

    let mut mesh = super::routing::MeshNetwork::new();
    mesh.add_node(node.clone());
    for is_json in [true, false] {
        let saved =
            crate::network_file::serialize_network_state(&mesh.to_state(), is_json).unwrap();
        let (loaded, _) = crate::network_file::deserialize_network_state(&saved, is_json).unwrap();
        assert_eq!(loaded.get_node(node.id), Some(&node));
    }
}

/// A node profile with all RF parameters fully resolved (either from the node's overrides or its system).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedNodeProfile {
    /// One transceiver per graph vertex. A site key groups its independent radios.
    #[serde(default, skip_serializing_if = "super::radio::Radio::is_default")]
    pub radio: super::radio::Radio,
    /// Empirical outgoing signal correction. Never included in regulatory EIRP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationDb>,
    pub antenna_vertical_response: Option<VerticalAntennaResponse>,
    pub antenna_pattern: Option<Arc<MeasuredAntennaPattern>>,
    pub id: NodeId,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub node_type: NodeType,
    pub tx_power_dbm: f64,
    pub rx_sensitivity_dbm: f64,
    pub receiver_noise_figure_db: f64,
    #[serde(default = "default_noise_equivalent_bandwidth_hz")]
    pub noise_equivalent_bandwidth_hz: f64,
    pub equipment_configuration_id: String,
    pub noise_floor_mode: crate::engine::ambient_noise::NoiseFloorMode,
    pub measured_noise_floors: Vec<crate::engine::ambient_noise::MeasuredNoiseFloor>,
    pub antenna_gain_dbi: f64,
    /// The height the user configured. Interpret it through
    /// [`ResolvedNodeProfile::height_agl_over`] rather than reading it as a
    /// height above ground: it is only AGL when the reference is
    /// [`HeightReference::Ground`].
    pub antenna_height_agl: f64,
    pub antenna_height_reference: HeightReference,
    pub system_loss_db: f64,
    /// Whether `antenna_gain_dbi` only applies along the boresight.
    pub antenna_directional: bool,
    /// Boresight heading in degrees true. Already resolved from
    /// `antenna_azimuth_target_id` when a lock is in effect.
    pub antenna_azimuth_deg: f64,
    /// Node the azimuth is locked onto, if any.
    pub antenna_azimuth_target_id: Option<NodeId>,
    pub antenna_front_to_back_db: f64,
    pub antenna_elevation_deg: f64,
    /// Per-node range override, if any. Systems carry no range of their own, so
    /// an unset override is resolved against the app-wide default instead.
    pub coverage_range_m: Option<f64>,
    pub coverage_resolution_m: f64,
    pub coverage_angular_resolution_deg: f64,
}

impl ResolvedNodeProfile {
    /// Calibrated prediction baseline. Physical power and receive gain do
    /// not change, even if both ends inherit the same calibration.
    pub fn prediction_dbm(&self) -> f64 {
        self.eirp() + self.calibration.map_or(0., CalibrationDb::value)
    }

    pub fn prediction_for_ray_dbm(&self, bearing: f64, elevation: f64) -> f64 {
        self.prediction_dbm() + self.pattern_offset_for_ray_db(bearing, elevation)
    }

    /// Gain change in dB relative to boresight for a ray at `bearing_deg` (true) and
    /// `elevation_deg` above the horizon: the azimuth offset plus the vertical offset.
    /// A measured pattern wins over the vertical response; with neither, only azimuth counts.
    pub fn pattern_offset_for_ray_db(&self, bearing_deg: f64, elevation_deg: f64) -> f64 {
        let horizontal = self.pattern_offset_db(bearing_deg);
        let offset = elevation_deg - self.antenna_elevation_deg;
        let vertical = self
            .antenna_pattern
            .as_ref()
            .and_then(|pattern| pattern.elevation_offset_db(offset))
            .or_else(|| {
                self.antenna_vertical_response
                    .as_ref()
                    .map(|response| response.offset_db(offset))
            })
            .unwrap_or(0.0);
        horizontal + vertical
    }

    pub fn eirp_for_ray(&self, bearing_deg: f64, elevation_deg: f64) -> f64 {
        self.eirp() + self.pattern_offset_for_ray_db(bearing_deg, elevation_deg)
    }

    pub fn gain_for_ray_dbi(&self, bearing_deg: f64, elevation_deg: f64) -> f64 {
        self.antenna_gain_dbi + self.pattern_offset_for_ray_db(bearing_deg, elevation_deg)
    }

    /// Whether this radio can ever produce a non-zero ray pattern offset.
    pub fn has_directional_pattern(&self) -> bool {
        self.antenna_directional
            || self.antenna_pattern.is_some()
            || self.antenna_vertical_response.is_some()
    }

    /// Whether any vertical pattern (modeled response or measured elevation cut) is configured.
    pub fn has_elevation_response(&self) -> bool {
        self.antenna_vertical_response.is_some()
            || self
                .antenna_pattern
                .as_ref()
                .is_some_and(|pattern| !pattern.elevation.is_empty())
    }
    /// Height of the antenna above bare earth, given the surface height at the
    /// site.
    ///
    /// `surface_height_m` is the composed clutter height for the location —
    /// measured `DSM - DTM` where LiDAR covers it, and the categorical
    /// land-cover height otherwise. A ground-referenced antenna ignores it; a
    /// surface-referenced one stands on top of it.
    pub fn height_agl_over(&self, surface_height_m: f64) -> f64 {
        match self.antenna_height_reference {
            HeightReference::Ground => self.antenna_height_agl,
            HeightReference::Surface => self.antenna_height_agl + surface_height_m.max(0.0),
        }
    }

    /// Calculates the Effective Isotropic Radiated Power (EIRP) of the node
    /// along its boresight.
    pub fn eirp(&self) -> f64 {
        self.tx_power_dbm + self.antenna_gain_dbi - self.system_loss_db
    }

    /// A half-wave dipole has approximately 2.15 dBi gain.
    pub fn erp_dbm(&self) -> f64 {
        self.eirp() - 2.15
    }

    /// EIRP toward a compass bearing, accounting for a directional pattern.
    pub fn eirp_toward(&self, bearing_deg: f64) -> f64 {
        self.eirp() + self.pattern_offset_db(bearing_deg)
    }

    /// Antenna gain toward a compass bearing, in dBi.
    pub fn gain_toward_dbi(&self, bearing_deg: f64) -> f64 {
        self.antenna_gain_dbi + self.pattern_offset_db(bearing_deg)
    }

    /// Horizontal offset from rated gain at a true bearing. A measured
    /// cut takes precedence and can have off-axis peaks, sidelobes and nulls.
    /// Without a cut an omni returns zero. The directional approximation
    /// applies half the front-to-back loss at 90 degrees and all at 180.
    pub fn pattern_offset_db(&self, bearing_deg: f64) -> f64 {
        if let Some(pattern) = &self.antenna_pattern {
            return pattern.azimuth_offset_db(bearing_deg - self.antenna_azimuth_deg);
        }
        if !self.antenna_directional {
            return 0.0;
        }
        let off_axis = (bearing_deg - self.antenna_azimuth_deg).to_radians();
        -self.antenna_front_to_back_db.max(0.0) * (1.0 - off_axis.cos()) / 2.0
    }

    /// Simplified beam for the profile aiming aid. The analytic taper
    /// reaches -3 dB when front_to_back * (1 - cos(theta)) / 2 = 3.
    /// A weaker taper has no crossing and uses a full circle.
    ///
    /// The display estimates vertical width from gain and analytic horizontal
    /// width. Measured cuts and modeled vertical response affect the actual
    /// budget through [`Self::pattern_offset_for_ray_db`], independently
    /// of this drawing. Tilt changes the elevation sampled from such a cut.
    pub fn beam(&self) -> AntennaBeam {
        let front_to_back = self.antenna_front_to_back_db.max(0.0);
        // Below 3 dB the taper bottoms out before it has given up half its
        // power, so there is no -3 dB crossing to report.
        let azimuth_beamwidth_deg = if !self.antenna_directional || front_to_back < 3.0 {
            360.0
        } else {
            2.0 * (1.0 - 6.0 / front_to_back)
                .clamp(-1.0, 1.0)
                .acos()
                .to_degrees()
        };
        let directivity = 10f64.powf(self.antenna_gain_dbi / 10.0);
        let elevation_beamwidth_deg =
            Some(BEAMWIDTH_PRODUCT_SQ_DEG / (directivity * azimuth_beamwidth_deg))
                .filter(|width| width.is_finite() && *width <= 180.0);
        AntennaBeam {
            azimuth_deg: self.antenna_azimuth_deg,
            tilt_deg: self.antenna_elevation_deg,
            directional: self.antenna_directional,
            azimuth_beamwidth_deg,
            elevation_beamwidth_deg,
        }
    }
}

impl NodeProfile {
    /// Resolves the effective parameters of this node given an optional parent system.
    ///
    /// Any azimuth lock is reported but not applied here: resolving it needs the
    /// target node's position, which only [`crate::graph::routing::MeshNetwork::resolve_node`]
    /// can look up.
    pub fn resolve(&self, system: Option<&SystemProfile>) -> ResolvedNodeProfile {
        let default_sys = SystemProfile::legacy_default();
        let sys = system.unwrap_or(&default_sys);

        let rx_sensitivity_dbm = self.rx_sensitivity_dbm.unwrap_or(sys.rx_sensitivity_dbm);
        // Floored at 1 Hz so the log10 below and the noise-floor model never see zero or negative.
        let noise_equivalent_bandwidth_hz = self
            .noise_equivalent_bandwidth_hz
            .unwrap_or(sys.noise_equivalent_bandwidth_hz)
            .max(1.0);
        // With no explicit figure, back out the noise figure that makes the legacy sensitivity
        // equal the thermal floor (kTB) in this bandwidth; never below 0 dB.
        let receiver_noise_figure_db = self
            .receiver_noise_figure_db
            .or(sys.receiver_noise_figure_db)
            .unwrap_or_else(|| {
                rx_sensitivity_dbm
                    - (crate::engine::ambient_noise::BOLTZMANN_290K_DBM_PER_HZ
                        + 10.0 * noise_equivalent_bandwidth_hz.log10())
            })
            .max(0.0);
        let equipment_configuration_id = self
            .equipment_configuration_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .or_else(|| {
                (!sys.equipment_configuration_id.trim().is_empty())
                    .then(|| sys.equipment_configuration_id.clone())
            })
            .unwrap_or_else(|| sys.id.clone());

        ResolvedNodeProfile {
            radio: self.radio,
            calibration: sys.calibration,
            antenna_vertical_response: self
                .antenna_vertical_response
                .clone()
                .or_else(|| sys.antenna_vertical_response.clone()),
            antenna_pattern: self
                .antenna_pattern
                .clone()
                .or_else(|| sys.antenna_pattern.clone()),
            id: self.id,
            name: self.active_name().to_string(),
            lat: self.lat,
            lon: self.lon,
            node_type: self.node_type.clone(),
            tx_power_dbm: self.tx_power_dbm.unwrap_or(sys.tx_power_dbm),
            rx_sensitivity_dbm,
            receiver_noise_figure_db,
            noise_equivalent_bandwidth_hz,
            equipment_configuration_id,
            noise_floor_mode: self.noise_floor_mode,
            measured_noise_floors: self.measured_noise_floors.clone(),
            antenna_gain_dbi: self.antenna_gain_dbi.unwrap_or(sys.antenna_gain_dbi),
            antenna_height_agl: self.antenna_height_agl.unwrap_or(sys.antenna_height_agl),
            antenna_height_reference: self
                .antenna_height_reference
                .unwrap_or(sys.antenna_height_reference),
            system_loss_db: self.system_loss_db.unwrap_or(sys.system_loss_db),
            antenna_directional: self.antenna_directional.unwrap_or(sys.antenna_directional),
            antenna_azimuth_deg: self.antenna_azimuth_deg.unwrap_or(sys.antenna_azimuth_deg),
            antenna_azimuth_target_id: self
                .antenna_azimuth_target_id
                .or(sys.antenna_azimuth_target_id),
            antenna_front_to_back_db: self
                .antenna_front_to_back_db
                .unwrap_or(sys.antenna_front_to_back_db),
            antenna_elevation_deg: self.antenna_elevation_deg,
            coverage_range_m: self.coverage_range_m,
            coverage_resolution_m: self.coverage_resolution_m,
            coverage_angular_resolution_deg: self.coverage_angular_resolution_deg,
        }
    }
}

/// The role a node plays in the mesh network.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum NodeType {
    #[default]
    Repeater,
    User,
    Marker,
}

impl NodeType {
    pub fn help(&self) -> &'static str {
        match self {
            Self::Repeater => "Connect this radio to users and other repeaters.",
            Self::User => "Connect this radio to repeaters. Two users cannot link directly.",
            Self::Marker => {
                "Keep a map annotation without radio calculations. This detaches the radio from a shared tower."
            }
        }
    }

    pub const ALL: &'static [NodeType] = &[NodeType::Repeater, NodeType::User, NodeType::Marker];

    pub fn label(&self) -> &'static str {
        match self {
            NodeType::Repeater => "Repeater",
            NodeType::User => "User",
            NodeType::Marker => "Marker",
        }
    }
}

/// Visual symbols for markers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MarkerIcon {
    #[default]
    Pin,
    Star,
    Flag,
    Home,
    Work,
    Store,
    Hospital,
    Police,
    Fire,
    School,
    Park,
    Water,
    Mountain,
    Camp,
    Warning,
    Information,
    Parking,
    Airport,
    Bus,
    Train,
    Restaurant,
    Coffee,
    Gas,
    Hotel,
    Monument,
    Museum,
    Library,
    Bank,
    PostOffice,
    Tools,
}

impl MarkerIcon {
    pub const ALL: &'static [MarkerIcon] = &[
        MarkerIcon::Pin,
        MarkerIcon::Star,
        MarkerIcon::Flag,
        MarkerIcon::Home,
        MarkerIcon::Work,
        MarkerIcon::Store,
        MarkerIcon::Hospital,
        MarkerIcon::Police,
        MarkerIcon::Fire,
        MarkerIcon::School,
        MarkerIcon::Park,
        MarkerIcon::Water,
        MarkerIcon::Mountain,
        MarkerIcon::Camp,
        MarkerIcon::Warning,
        MarkerIcon::Information,
        MarkerIcon::Parking,
        MarkerIcon::Airport,
        MarkerIcon::Bus,
        MarkerIcon::Train,
        MarkerIcon::Restaurant,
        MarkerIcon::Coffee,
        MarkerIcon::Gas,
        MarkerIcon::Hotel,
        MarkerIcon::Monument,
        MarkerIcon::Museum,
        MarkerIcon::Library,
        MarkerIcon::Bank,
        MarkerIcon::PostOffice,
        MarkerIcon::Tools,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            MarkerIcon::Pin => "Pin",
            MarkerIcon::Star => "Star",
            MarkerIcon::Flag => "Flag",
            MarkerIcon::Home => "Home",
            MarkerIcon::Work => "Work",
            MarkerIcon::Store => "Store",
            MarkerIcon::Hospital => "Hospital",
            MarkerIcon::Police => "Police",
            MarkerIcon::Fire => "Fire",
            MarkerIcon::School => "School",
            MarkerIcon::Park => "Park",
            MarkerIcon::Water => "Water",
            MarkerIcon::Mountain => "Mountain",
            MarkerIcon::Camp => "Camp",
            MarkerIcon::Warning => "Warning",
            MarkerIcon::Information => "Info",
            MarkerIcon::Parking => "Parking",
            MarkerIcon::Airport => "Airport",
            MarkerIcon::Bus => "Bus",
            MarkerIcon::Train => "Train",
            MarkerIcon::Restaurant => "Restaurant",
            MarkerIcon::Coffee => "Coffee",
            MarkerIcon::Gas => "Gas",
            MarkerIcon::Hotel => "Hotel",
            MarkerIcon::Monument => "Monument",
            MarkerIcon::Museum => "Museum",
            MarkerIcon::Library => "Library",
            MarkerIcon::Bank => "Bank",
            MarkerIcon::PostOffice => "Post Office",
            MarkerIcon::Tools => "Tools",
        }
    }

    pub fn icon_text(&self) -> &'static str {
        match self {
            MarkerIcon::Pin => "📍",
            MarkerIcon::Star => "⭐",
            MarkerIcon::Flag => "🚩",
            MarkerIcon::Home => "🏠",
            MarkerIcon::Work => "🏢",
            MarkerIcon::Store => "🏪",
            MarkerIcon::Hospital => "🏥",
            MarkerIcon::Police => "🚓",
            MarkerIcon::Fire => "🚒",
            MarkerIcon::School => "🏫",
            MarkerIcon::Park => "🌲",
            MarkerIcon::Water => "💧",
            MarkerIcon::Mountain => "⛰️",
            MarkerIcon::Camp => "⛺",
            MarkerIcon::Warning => "⚠️",
            MarkerIcon::Information => "ℹ️",
            MarkerIcon::Parking => "🅿️",
            MarkerIcon::Airport => "✈️",
            MarkerIcon::Bus => "🚌",
            MarkerIcon::Train => "🚆",
            MarkerIcon::Restaurant => "🍽️",
            MarkerIcon::Coffee => "☕",
            MarkerIcon::Gas => "⛽",
            MarkerIcon::Hotel => "🏨",
            MarkerIcon::Monument => "🏛️",
            MarkerIcon::Museum => "🖼️",
            MarkerIcon::Library => "📚",
            MarkerIcon::Bank => "🏦",
            MarkerIcon::PostOffice => "🏤",
            MarkerIcon::Tools => "🛠️",
        }
    }
}

/// Initial great-circle bearing from one point to another, in degrees true
/// (0 = North, 90 = East). Returns a value in `[0, 360)`.
pub fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (phi1, phi2) = (lat1.to_radians(), lat2.to_radians());
    let d_lon = (lon2 - lon1).to_radians();
    let y = d_lon.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * d_lon.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Represents a unidirectional RF link between two nodes in the mesh.
/// In a real network, links are generally bidirectional but may have asymmetrical properties.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectedLink {
    /// ID of the node transmitting the signal.
    pub source_id: NodeId,
    /// ID of the node receiving the signal.
    pub target_id: NodeId,
    /// Total signal loss over the path in dB (includes free space, terrain, etc.).
    pub path_loss_db: f64,
    /// Signal-to-Noise Ratio (or margin above sensitivity) in dB.
    pub snr_db: f64,
    /// Received Signal Level in dBm.
    pub rsl_dbm: f64,
    /// Receiver noise provenance used for this directed link. Older saved
    /// networks omit it and are recalculated with the ambient-noise model.
    #[serde(default)]
    pub receiver_noise: Option<crate::engine::ambient_noise::NoiseFloorSelection>,
    /// Which model produced `path_loss_db`, and how confident we are in it.
    ///
    /// Defaulted so networks saved before provenance existed still load; they
    /// come back as ITM, which is what they were.
    #[serde(default)]
    pub provenance: crate::engine::propagation::PredictionProvenance,
}

impl NodeProfile {
    /// A site record replaces the whole system record, including access.
    pub fn repeater_record(
        &self,
        mesh: &super::routing::MeshNetwork,
    ) -> Option<super::repeater::Repeater> {
        self.repeater.or_else(|| {
            self.system_id
                .as_deref()
                .and_then(|id| mesh.get_system(id))?
                .repeater
        })
    }

    /// Returns the active name of the node. If `name` is empty, returns `id`.
    pub fn active_name(&self) -> String {
        if self.name.is_empty() {
            format!("Node {}", self.id)
        } else {
            self.name.clone()
        }
    }

    /// Returns the short string for the UI. Uses overridden `shortname` if set,
    /// otherwise calls `generate_shortname`.
    pub fn short_string(&self, settings: &ShortnameSettings) -> String {
        if let Some(s) = &self.shortname
            && !s.trim().is_empty()
        {
            return s.clone();
        }
        generate_shortname(&self.active_name(), settings)
    }
}

/// How generated shortnames are made. One value per app; every view passes it
/// through so the map, lists and editor agree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShortnameSettings {
    /// Maximum length in user-perceived characters.
    pub max_len: usize,
    /// What to do when approved abbreviations are not enough.
    pub fallback: crate::shortname::FallbackMode,
    /// US state or territory code (`WA`) whose place aliases apply, if any.
    pub region: Option<String>,
}

impl Default for ShortnameSettings {
    fn default() -> Self {
        Self {
            max_len: 8,
            fallback: crate::shortname::FallbackMode::Off,
            region: None,
        }
    }
}

/// A generated shortname, and whether it met the target length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortnameOutcome {
    pub text: String,
    pub fits: bool,
    pub graphemes: usize,
}

/// Regions with place aliases in the shipped dictionaries, as (code, name).
pub fn shortname_alias_regions() -> Vec<(String, String)> {
    let dictionary = crate::shortname::builtin().dictionary();
    let label = |code: &str| {
        let entity = format!("US-{code}");
        dictionary
            .entries
            .iter()
            .find(|e| e.requires.entity_id.as_deref() == Some(entity.as_str()))
            .and_then(|e| e.label.clone())
            .unwrap_or_else(|| code.to_string())
    };
    let mut regions: Vec<(String, String)> = dictionary
        .entries
        .iter()
        .filter(|e| e.kind == crate::shortname::dictionary::EntryKind::Place)
        .filter(|e| e.requires.country.as_deref() == Some("US"))
        .filter_map(|e| e.requires.admin1.clone())
        .map(|code| {
            let name = label(&code);
            (code, name)
        })
        .collect();
    regions.sort();
    regions.dedup();
    regions
}

/// Shortens `input` with the recognizable-name engine (see
/// [`crate::shortname`]). Results are memoized per thread because views ask
/// for every visible node's shortname on every frame.
pub fn shortname_outcome(input: &str, settings: &ShortnameSettings) -> ShortnameOutcome {
    use crate::shortname::{Context, GraphemeAdapter, Policy, PrepareOptions, ShortenResult};
    use std::cell::RefCell;
    use std::num::NonZeroUsize;

    type Key = (String, ShortnameSettings);
    thread_local! {
        static CACHE: RefCell<lru::LruCache<Key, ShortnameOutcome>> =
            RefCell::new(lru::LruCache::new(NonZeroUsize::new(4096).unwrap()));
    }
    let key = (input.to_string(), settings.clone());
    if let Some(hit) = CACHE.with(|cache| cache.borrow_mut().get(&key).cloned()) {
        return hit;
    }

    let shortener = crate::shortname::builtin().with_policy(Policy {
        fallback: settings.fallback,
        ..Policy::default()
    });
    let options = PrepareOptions {
        context: Context {
            language: Some("en".into()),
            country: settings.region.as_ref().map(|_| "US".to_string()),
            admin1: settings.region.clone(),
            ..Context::default()
        },
        protected_spans: Vec::new(),
    };
    let outcome = match shortener.shorten(input, settings.max_len, &options) {
        Ok(ShortenResult::Fits(fitted)) => ShortnameOutcome {
            text: fitted.text,
            fits: true,
            graphemes: fitted.graphemes,
        },
        // The closest the conservative path gets: shown longer than the
        // target rather than cut somewhere unrecognizable.
        Ok(ShortenResult::NoFit(not)) => ShortnameOutcome {
            text: not.last_candidate.text,
            fits: false,
            graphemes: not.last_candidate.graphemes,
        },
        // Only an absurdly long name gets here. Show it as written.
        Err(_) => ShortnameOutcome {
            text: input.to_string(),
            fits: false,
            graphemes: crate::shortname::PinnedSegmenter.count(input),
        },
    };
    CACHE.with(|cache| cache.borrow_mut().put(key, outcome.clone()));
    outcome
}

/// Generates a shortname from a descriptive name.
pub fn generate_shortname(input: &str, settings: &ShortnameSettings) -> String {
    shortname_outcome(input, settings).text
}

pub const FORTUITY_FULL_DISTANCE_M: f64 = 804_672.0; // 500 international miles.

/// Map-styling score in 0..=1 that grows with both link length (saturating at 500 miles) and SNR
/// (saturating at 30 dB): long links that still work score high. Non-finite input scores 0.
pub fn calculate_terrain_fortuity(distance_m: f64, snr_db: f64) -> f64 {
    if !distance_m.is_finite() || !snr_db.is_finite() {
        return 0.0;
    }
    // Normalize distance to the default full-credit reference of 500 miles.
    let norm_dist = (distance_m / FORTUITY_FULL_DISTANCE_M).clamp(0.0, 1.0);
    // Normalize SNR between 0 and 1, assuming range is 0 to 30 dB.
    let norm_snr = (snr_db / 30.0).clamp(0.0, 1.0);
    norm_dist * norm_snr
}

/// Derives a `NodeId` from a string key (e.g. an imported callsign) so re-imports reuse the same
/// ID.
///
/// The resulting IDs are stored in saved network files as node IDs, and a re-import finds its
/// earlier nodes by deriving the same ID again. So this function must keep returning exactly
/// these values: changing the hash would orphan every node already imported. It is a truncated
/// 64-bit hash, so collisions are possible (callers that mint IDs for new nodes should check the
/// network for an existing one). `DefaultHasher::new()` uses fixed keys, and its output is
/// pinned by `deterministic_ids_are_pinned`; if a Rust upgrade ever changes it, that test fails
/// and the old algorithm must be carried here explicitly instead.
pub fn deterministic_id(s: &str) -> NodeId {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish() as NodeId
}

#[cfg(test)]
mod tests {
    #[test]
    fn both_range_labels_lead_with_the_preferred_unit() {
        use super::RangeCircleDistanceLabels::{Both, Metric};
        assert_eq!(
            Both.format_distance(5_000.0).as_deref(),
            Some("5 km (3.11 mi)")
        );
        assert_eq!(
            Both.format_distance_in(5_000.0, true).as_deref(),
            Some("3.11 mi (5 km)")
        );
        assert_eq!(
            Metric.format_distance_in(5_000.0, true).as_deref(),
            Some("5 km")
        );
    }

    #[test]
    fn system_summary_leads_with_the_preferred_height_unit() {
        let system = super::SystemProfile {
            antenna_height_agl: 6.0,
            ..super::SystemProfile::default()
        };
        assert!(system.short_string().contains("@6m/20'"));
        assert_eq!(system.short_string(), system.short_string_with(false));
        assert!(system.short_string_with(true).contains("@20'/6m"));
    }

    #[test]
    fn deterministic_ids_are_pinned() {
        // Saved networks store these IDs; see `deterministic_id`.
        assert_eq!(
            [
                super::deterministic_id("A"),
                super::deterministic_id("TEST_NODE"),
                super::deterministic_id("fcc:12345")
            ],
            [3_357_271_715, 293_421_519, 3_500_031_928]
        );
    }

    #[test]
    fn pocket_defaults_new_profiles_and_starter_radios_use_narrow_bandwidth() {
        let system = super::SystemProfile::default();
        let resolved = super::NodeProfile::default().resolve(Some(&system));
        assert_eq!(resolved.noise_equivalent_bandwidth_hz, 62_500.0);
        assert!((resolved.receiver_noise_figure_db - 26.021_199_826_559_25).abs() < 1e-9);

        let starters = super::SystemProfile::starter_set();
        assert_eq!(starters[0].id, "Default System");
        assert_eq!(starters[0].name, "Basic - Single-Story");
        assert!(
            starters
                .iter()
                .all(|profile| profile.noise_equivalent_bandwidth_hz == 62_500.0)
        );
        let pocket = starters
            .iter()
            .find(|profile| profile.name == "Pocket Node")
            .unwrap();
        let resolved = super::NodeProfile::default().resolve(Some(pocket));
        assert_eq!(resolved.tx_power_dbm, 22.0);
        assert_eq!(resolved.antenna_gain_dbi, 0.0);
        assert_eq!(resolved.antenna_height_agl, 1.0);
        assert_eq!(
            resolved.antenna_height_reference,
            super::HeightReference::Ground
        );
        assert_eq!(resolved.system_loss_db, 0.0);
        assert_eq!(resolved.rx_sensitivity_dbm, -100.0);
        assert!(!resolved.antenna_directional);
        assert!(pocket.receiver_noise_figure_db.is_none());
    }

    #[test]
    fn pocket_defaults_preserve_old_missing_bandwidth_and_explicit_radio_values() {
        let old_profile = serde_json::json!({
            "id": "saved receiver", "name": "saved receiver",
            "tx_power_dbm": 18.0, "rx_sensitivity_dbm": -105.0,
            "antenna_gain_dbi": 3.0, "antenna_height_agl": 12.0, "system_loss_db": 1.0
        });
        let system: super::SystemProfile = serde_json::from_value(old_profile.clone()).unwrap();
        assert_eq!(
            super::NodeProfile::default()
                .resolve(Some(&system))
                .noise_equivalent_bandwidth_hz,
            125_000.0
        );
        for bandwidth in [62_500.0, 125_000.0, 250_000.0] {
            let mut saved = old_profile.clone();
            saved["noise_equivalent_bandwidth_hz"] = serde_json::json!(bandwidth);
            saved["receiver_noise_figure_db"] = serde_json::json!(6.0);
            let system: super::SystemProfile = serde_json::from_value(saved).unwrap();
            let saved = serde_json::to_value(&system).unwrap();
            let loaded: super::SystemProfile = serde_json::from_value(saved).unwrap();
            let resolved = super::NodeProfile::default().resolve(Some(&loaded));
            assert_eq!(resolved.noise_equivalent_bandwidth_hz, bandwidth);
            assert_eq!(resolved.receiver_noise_figure_db, 6.0);
            assert_eq!(resolved.tx_power_dbm, 18.0);
        }
        let unassigned = super::NodeProfile::default().resolve(None);
        assert_eq!(unassigned.noise_equivalent_bandwidth_hz, 125_000.0);
        assert_eq!(unassigned.tx_power_dbm, 22.0);
        assert_eq!(unassigned.antenna_gain_dbi, 2.0);
        assert_eq!(unassigned.antenna_height_agl, 6.0);
    }

    #[test]
    fn measured_patterns_share_samples_across_authored_and_resolved_snapshots() {
        let pattern: super::MeasuredAntennaPattern = serde_json::from_value(serde_json::json!({
            "name": "shared fixture",
            "azimuth": [
                {"angle_deg": 0.0, "relative_gain_db": 0.0},
                {"angle_deg": 90.0, "relative_gain_db": -6.0},
                {"angle_deg": 180.0, "relative_gain_db": -30.0}
            ],
            "elevation": []
        }))
        .unwrap();
        let mut system = super::SystemProfile {
            antenna_pattern: Some(pattern.into()),
            ..super::SystemProfile::default()
        };
        let node = super::NodeProfile::default();
        let original = system.antenna_pattern.as_ref().unwrap();
        let original_samples = original.azimuth.as_ptr();
        let original_json = serde_json::to_value(original).unwrap();
        let resolved = node.resolve(Some(&system));
        let frozen = resolved.clone();
        let inherited = resolved.antenna_pattern.as_ref().unwrap();
        assert_eq!(inherited.azimuth.as_ptr(), original_samples);
        assert_eq!(
            frozen.antenna_pattern.as_ref().unwrap().azimuth.as_ptr(),
            original_samples
        );
        let authored = super::NodeProfile {
            antenna_pattern: resolved.antenna_pattern.clone(),
            ..node
        };
        assert_eq!(
            authored
                .clone()
                .antenna_pattern
                .as_ref()
                .unwrap()
                .azimuth
                .as_ptr(),
            original_samples
        );
        let saved = serde_json::to_value(&authored).unwrap();
        assert_eq!(saved["antenna_pattern"], original_json);
        let loaded: super::NodeProfile = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.antenna_pattern, authored.antenna_pattern);
        system.antenna_pattern = None;
        assert!(
            super::NodeProfile::default()
                .resolve(Some(&system))
                .antenna_pattern
                .is_none()
        );
        assert_eq!(
            frozen.antenna_pattern.as_ref().unwrap().azimuth.as_ptr(),
            original_samples
        );
        assert_eq!(
            serde_json::to_value(frozen.antenna_pattern.as_ref().unwrap()).unwrap(),
            original_json
        );
    }

    #[test]
    fn optional_antenna_response_survives_authored_roundtrip() {
        let mut source = serde_json::to_value(super::NodeProfile::default()).unwrap();
        source["antenna_vertical_response"] =
            serde_json::json!({"beamwidth_deg": 10.0, "maximum_attenuation_db": 20.0});
        source["antenna_pattern"] = serde_json::json!({"name": "fixture", "azimuth": [{"angle_deg": 0.0, "relative_gain_db": 0.0}, {"angle_deg": 90.0, "relative_gain_db": -6.0}, {"angle_deg": 180.0, "relative_gain_db": -30.0}], "elevation": []});
        let node: super::NodeProfile = serde_json::from_value(source.clone()).unwrap();
        let saved = serde_json::to_value(node).unwrap();
        assert_eq!(
            saved["antenna_vertical_response"],
            source["antenna_vertical_response"]
        );
        assert_eq!(saved["antenna_pattern"], source["antenna_pattern"]);
    }
    use super::*;

    fn shortname(input: &str, max_len: usize) -> String {
        generate_shortname(
            input,
            &ShortnameSettings {
                max_len,
                ..ShortnameSettings::default()
            },
        )
    }

    #[test]
    fn shortnames_leave_fitting_names_alone_and_use_approved_forms() {
        assert_eq!(shortname("name", 4), "name");
        assert_eq!(shortname("Phinney Ridge", 10), "PhinneyRdg");
        assert_eq!(shortname("📡 Mountain Tower", 10), "📡MtnTower");
    }

    #[test]
    fn a_name_that_cannot_fit_is_shown_as_close_as_the_path_gets() {
        let outcome = shortname_outcome("Cougar Lookout", &ShortnameSettings::default());
        assert!(!outcome.fits);
        assert_eq!(outcome.text, "CougarLookout");
        let clipped = shortname_outcome(
            "Cougar Lookout",
            &ShortnameSettings {
                fallback: crate::shortname::FallbackMode::Prefix,
                ..ShortnameSettings::default()
            },
        );
        assert!(clipped.fits);
        assert_eq!(clipped.text, "CougLook");
    }

    #[test]
    fn the_region_setting_enables_its_place_aliases() {
        let washington = ShortnameSettings {
            max_len: 6,
            region: Some("WA".into()),
            ..ShortnameSettings::default()
        };
        assert_eq!(
            generate_shortname("Olympia Mountain", &washington),
            "OlyMtn"
        );
        assert_eq!(shortname("Olympia Mountain", 6), "OlympiaMtn");
        let regions = shortname_alias_regions();
        assert!(regions.contains(&("WA".to_string(), "Washington".to_string())));
        assert!(regions.contains(&("OR".to_string(), "Oregon".to_string())));
    }

    #[test]
    fn terrain_fortuity_stays_in_its_normalized_range() {
        assert_eq!(
            calculate_terrain_fortuity(FORTUITY_FULL_DISTANCE_M, 30.0),
            1.0
        );
        assert_eq!(
            calculate_terrain_fortuity(FORTUITY_FULL_DISTANCE_M / 2.0, 15.0),
            0.25
        );
        assert_eq!(
            calculate_terrain_fortuity(FORTUITY_FULL_DISTANCE_M * 2.0, 60.0),
            1.0
        );
        assert_eq!(calculate_terrain_fortuity(-1.0, -1.0), 0.0);
        assert_eq!(calculate_terrain_fortuity(f64::NAN, 30.0), 0.0);
    }

    #[test]
    fn legacy_coverage_range_sentinel_loads_as_an_unset_override() {
        let legacy = r#"{"id":1,"lat":1.0,"lon":2.0,"tx_power_dbm":null,
            "rx_sensitivity_dbm":null,"antenna_gain_dbi":null,"antenna_height_agl":null,
            "system_loss_db":null,"coverage_range_m":0.0}"#;
        let node: NodeProfile = serde_json::from_str(legacy).unwrap();
        assert_eq!(node.coverage_range_m, None);

        // An explicit positive legacy value stays an active override.
        let overridden = legacy.replace("\"coverage_range_m\":0.0", "\"coverage_range_m\":5000.0");
        let node: NodeProfile = serde_json::from_str(&overridden).unwrap();
        assert_eq!(node.coverage_range_m, Some(5000.0));

        // Networks saved before the field existed stay unset too.
        let missing = legacy.replace(",\"coverage_range_m\":0.0", "");
        let node: NodeProfile = serde_json::from_str(&missing).unwrap();
        assert_eq!(node.coverage_range_m, None);
    }

    fn node_at(height_m: f64, reference: HeightReference) -> ResolvedNodeProfile {
        let system = SystemProfile {
            antenna_height_agl: height_m,
            antenna_height_reference: reference,
            ..Default::default()
        };
        NodeProfile::default().resolve(Some(&system))
    }

    #[test]
    fn a_ground_referenced_antenna_ignores_what_stands_around_it() {
        let node = node_at(6.0, HeightReference::Ground);
        // The terrain profile is bare earth, so a mast is simply its own height
        // above ground whatever the trees beside it are doing. Whether those
        // trees matter is decided by the ray traversal, not by this number.
        assert_eq!(node.height_agl_over(0.0), 6.0);
        assert_eq!(node.height_agl_over(10.0), 6.0);
        assert_eq!(node.height_agl_over(35.0), 6.0);
    }

    #[test]
    fn a_surface_referenced_antenna_stands_on_whatever_is_there() {
        let node = node_at(1.0, HeightReference::Surface);
        // One meter above a 10 m roof is 11 m above bare earth. The roof height
        // never has to be entered by hand, which is the whole point.
        assert_eq!(node.height_agl_over(10.0), 11.0);
        assert_eq!(node.height_agl_over(30.0), 31.0);
        // With nothing measured at the site it degrades to plain AGL rather
        // than inventing a structure.
        assert_eq!(node.height_agl_over(0.0), 1.0);
        // A negative or absent surface cannot pull the antenna underground.
        assert_eq!(node.height_agl_over(-5.0), 1.0);
    }

    #[test]
    fn a_node_can_override_only_the_reference_and_keep_the_system_height() {
        let system = SystemProfile {
            antenna_height_agl: 6.0,
            ..Default::default()
        };
        let node = NodeProfile {
            antenna_height_reference: Some(HeightReference::Surface),
            ..Default::default()
        };

        let resolved = node.resolve(Some(&system));
        assert_eq!(resolved.antenna_height_agl, 6.0);
        assert_eq!(resolved.antenna_height_reference, HeightReference::Surface);
        assert_eq!(resolved.height_agl_over(12.0), 18.0);
    }

    #[test]
    fn changing_the_height_reference_forces_a_recalculation() {
        let before = NodeProfile::default();
        let mut after = before.clone();
        after.antenna_height_reference = Some(HeightReference::Surface);
        assert!(before.rf_properties_changed(&after));
    }

    #[test]
    fn networks_saved_before_surface_referenced_heights_stay_ground_referenced() {
        let legacy_system = r#"{"id":"S","name":"Legacy","tx_power_dbm":30.0,
            "rx_sensitivity_dbm":-100.0,"antenna_gain_dbi":9.0,
            "antenna_height_agl":10.0,"system_loss_db":1.0}"#;
        let system: SystemProfile = serde_json::from_str(legacy_system).unwrap();
        assert_eq!(system.antenna_height_reference, HeightReference::Ground);

        let legacy_node = r#"{"id":1,"lat":1.0,"lon":2.0,"tx_power_dbm":null,
            "rx_sensitivity_dbm":null,"antenna_gain_dbi":null,"antenna_height_agl":null,
            "system_loss_db":null}"#;
        let node: NodeProfile = serde_json::from_str(legacy_node).unwrap();
        assert_eq!(node.antenna_height_reference, None);

        // An untouched legacy network keeps its original geometry: plain height
        // above ground, unaffected by whatever the surface model finds.
        let resolved = node.resolve(Some(&system));
        assert_eq!(resolved.height_agl_over(15.0), 10.0);
        assert_eq!(resolved.height_agl_over(0.0), 10.0);
    }

    #[test]
    fn networks_saved_before_directional_antennas_load_as_omni() {
        let legacy_system = r#"{"id":"S","name":"Legacy","tx_power_dbm":30.0,
            "rx_sensitivity_dbm":-100.0,"antenna_gain_dbi":9.0,
            "antenna_height_agl":10.0,"system_loss_db":1.0}"#;
        let system: SystemProfile = serde_json::from_str(legacy_system).unwrap();
        assert!(!system.antenna_directional);
        assert_eq!(system.antenna_front_to_back_db, DEFAULT_FRONT_TO_BACK_DB);

        // Older node files stored a bare azimuth even though nothing used it.
        let legacy_node = r#"{"id":1,"lat":1.0,"lon":2.0,"tx_power_dbm":null,
            "rx_sensitivity_dbm":null,"antenna_gain_dbi":null,"antenna_height_agl":null,
            "system_loss_db":null,"antenna_azimuth_deg":45.0}"#;
        let node: NodeProfile = serde_json::from_str(legacy_node).unwrap();
        assert_eq!(node.antenna_azimuth_deg, Some(45.0));
        assert_eq!(node.antenna_directional, None);

        // Inheriting the system leaves the node omni, so its gain is flat.
        let resolved = node.resolve(Some(&system));
        assert!(!resolved.antenna_directional);
        assert_eq!(resolved.pattern_offset_db(180.0), 0.0);
        assert_eq!(resolved.gain_toward_dbi(180.0), 9.0);
    }

    #[test]
    fn the_azimuth_beamwidth_is_where_the_patterns_own_taper_passes_three_db_down() {
        let system = SystemProfile {
            antenna_gain_dbi: 12.0,
            antenna_directional: true,
            antenna_azimuth_deg: 90.0,
            antenna_front_to_back_db: 20.0,
            ..SystemProfile::default()
        };
        let resolved = NodeProfile {
            id: 1,
            ..NodeProfile::default()
        }
        .resolve(Some(&system));
        let beam = resolved.beam();

        // Walking the reported half-width off the boresight must land on the
        // -3 dB point of the very taper the link budget charges.
        let half = beam.azimuth_beamwidth_deg / 2.0;
        assert!((resolved.pattern_offset_db(90.0 + half) + 3.0).abs() < 1e-9);
        assert!((resolved.pattern_offset_db(90.0 - half) + 3.0).abs() < 1e-9);
        assert!(beam.covers_azimuth(90.0 + half - 0.5));
        assert!(!beam.covers_azimuth(90.0 + half + 0.5));

        // Off-axis angles are signed and wrap the short way around.
        assert!((beam.azimuth_off_axis_deg(100.0) - 10.0).abs() < 1e-9);
        assert!((beam.azimuth_off_axis_deg(80.0) + 10.0).abs() < 1e-9);
        assert!((beam.azimuth_off_axis_deg(350.0) + 100.0).abs() < 1e-9);
    }

    #[test]
    fn the_reported_beamwidth_matches_a_scan_of_the_pattern() {
        // Independent of the closed form: walk the pattern in fine steps, find
        // where it first drops half its power, and check that the reported
        // beamwidth is the full width between those two points — one on each
        // side of the boresight, which is what a half-power beamwidth means.
        for front_to_back in [10.0, 20.0, 25.0, 30.0, 40.0] {
            let system = SystemProfile {
                antenna_directional: true,
                antenna_azimuth_deg: 0.0,
                antenna_front_to_back_db: front_to_back,
                ..SystemProfile::default()
            };
            let resolved = NodeProfile {
                id: 1,
                ..NodeProfile::default()
            }
            .resolve(Some(&system));

            let mut scanned_half = None;
            let mut off_axis = 0.0;
            while off_axis <= 180.0 {
                if resolved.pattern_offset_db(off_axis) <= -3.0 {
                    scanned_half = Some(off_axis);
                    break;
                }
                off_axis += 0.001;
            }
            let scanned_half = scanned_half.expect("the taper reaches -3 dB");
            let reported = resolved.beam().azimuth_beamwidth_deg;
            assert!(
                (reported - 2.0 * scanned_half).abs() < 0.01,
                "F/B {front_to_back}: reported {reported}, scan found -3 dB at {scanned_half}"
            );

            // The pattern is symmetric, so the far edge is the mirror of the
            // near one and neither is more than half the width away.
            assert!((resolved.pattern_offset_db(-scanned_half) + 3.0).abs() < 0.01);
            assert!(resolved.pattern_offset_db(reported / 2.0 - 1.0) > -3.0);
        }
    }

    #[test]
    fn a_shallow_front_to_back_ratio_never_gives_up_half_its_power() {
        // The taper bottoms out at the front-to-back figure, so below 3 dB
        // there is no -3 dB crossing anywhere on the circle.
        let system = SystemProfile {
            antenna_directional: true,
            antenna_front_to_back_db: 2.0,
            ..SystemProfile::default()
        };
        let resolved = NodeProfile {
            id: 1,
            ..NodeProfile::default()
        }
        .resolve(Some(&system));
        let beam = resolved.beam();
        assert_eq!(beam.azimuth_beamwidth_deg, 360.0);
        assert!(!beam.has_azimuth_beam());
        assert!(beam.covers_azimuth(180.0));
    }

    #[test]
    fn the_elevation_beamwidth_narrows_as_gain_rises() {
        let narrow = SystemProfile {
            antenna_gain_dbi: 18.0,
            antenna_directional: true,
            antenna_front_to_back_db: 30.0,
            ..SystemProfile::default()
        };
        let beam = NodeProfile {
            id: 1,
            antenna_elevation_deg: -2.0,
            ..NodeProfile::default()
        }
        .resolve(Some(&narrow))
        .beam();

        let elevation = beam.elevation_beamwidth_deg.expect("18 dBi implies a beam");
        // Gain, azimuth width and elevation width close the power budget.
        let directivity = 10f64.powf(18.0 / 10.0);
        assert!(
            (directivity * beam.azimuth_beamwidth_deg * elevation - BEAMWIDTH_PRODUCT_SQ_DEG).abs()
                < 1e-6
        );

        // Tilt aims that beam: a path arriving level is off the boresight by
        // the whole down-tilt.
        assert!((beam.elevation_off_axis_deg(0.0) - 2.0).abs() < 1e-9);
        assert!(beam.covers_elevation(-2.0));
        assert!(!beam.covers_elevation(-2.0 + elevation));

        // An omni that gives away gain has to be spreading power everywhere,
        // and there is no elevation beam left to report.
        let flat = NodeProfile {
            id: 1,
            antenna_gain_dbi: Some(-6.0),
            ..NodeProfile::default()
        }
        .resolve(None)
        .beam();
        assert_eq!(flat.azimuth_beamwidth_deg, 360.0);
        assert_eq!(flat.elevation_beamwidth_deg, None);
        assert!(flat.covers_elevation(45.0));

        // A 6 dBi omni does have to trade elevation for that gain.
        let gainy_omni = NodeProfile {
            id: 1,
            antenna_gain_dbi: Some(6.0),
            ..NodeProfile::default()
        }
        .resolve(None)
        .beam();
        let width = gainy_omni
            .elevation_beamwidth_deg
            .expect("6 dBi implies a beam");
        assert!((width - 22.6).abs() < 0.5, "unexpected width {width}");
    }

    #[test]
    fn a_locked_azimuth_moves_the_beam_with_its_target() {
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            lat: 0.0,
            lon: 0.0,
            antenna_directional: Some(true),
            antenna_azimuth_deg: Some(0.0),
            antenna_azimuth_target_id: Some(2),
            ..NodeProfile::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            lat: 0.0,
            lon: 1.0,
            ..NodeProfile::default()
        });

        let beam = mesh.resolve_node(1).expect("node 1 resolves").beam();
        assert!((beam.azimuth_deg - 90.0).abs() < 1e-6);
        assert!((beam.azimuth_off_axis_deg(90.0)).abs() < 1e-6);
    }

    #[test]
    fn a_directional_pattern_tapers_from_the_boresight_to_the_back() {
        let system = SystemProfile {
            antenna_gain_dbi: 12.0,
            antenna_directional: true,
            antenna_azimuth_deg: 90.0,
            antenna_front_to_back_db: 20.0,
            ..SystemProfile::default()
        };
        let resolved = NodeProfile {
            id: 1,
            ..NodeProfile::default()
        }
        .resolve(Some(&system));

        // Full gain on the boresight, the whole ratio off the back, half of it
        // off either side, and the same value either side of the boresight.
        assert!((resolved.gain_toward_dbi(90.0) - 12.0).abs() < 1e-9);
        assert!((resolved.gain_toward_dbi(270.0) - (-8.0)).abs() < 1e-9);
        assert!((resolved.gain_toward_dbi(0.0) - 2.0).abs() < 1e-9);
        assert!((resolved.gain_toward_dbi(180.0) - 2.0).abs() < 1e-9);
        // Bearings outside 0-360 and wrapped ones agree.
        assert!((resolved.gain_toward_dbi(450.0) - resolved.gain_toward_dbi(90.0)).abs() < 1e-9);

        // A node override wins over the system it inherits from.
        let omni_node = NodeProfile {
            id: 1,
            antenna_directional: Some(false),
            ..NodeProfile::default()
        }
        .resolve(Some(&system));
        assert_eq!(omni_node.gain_toward_dbi(270.0), 12.0);
    }

    #[test]
    fn bearings_run_clockwise_from_true_north() {
        // Due north, east, south and west of a point on the equator.
        assert!((bearing_deg(0.0, 0.0, 1.0, 0.0) - 0.0).abs() < 1e-6);
        assert!((bearing_deg(0.0, 0.0, 0.0, 1.0) - 90.0).abs() < 1e-6);
        assert!((bearing_deg(0.0, 0.0, -1.0, 0.0) - 180.0).abs() < 1e-6);
        assert!((bearing_deg(0.0, 0.0, 0.0, -1.0) - 270.0).abs() < 1e-6);
        // Always normalized into [0, 360).
        let b = bearing_deg(47.6, -122.3, 47.5, -122.4);
        assert!((0.0..360.0).contains(&b));
    }

    #[test]
    fn range_circles_config_round_trips_through_serde() {
        let cfg = RangeCirclesConfig {
            spacing_m: 2500.0,
            max_distance_m: 15000.0,
            color: [255, 100, 50, 128],
            outline_color: [10, 20, 30, 255],
            distance_labels: RangeCircleDistanceLabels::Both,
            line_width: 2.0,
            outline_width: 4.0,
            text_size: 14.0,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: RangeCirclesConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn legacy_range_circles_without_outline_color_deserializes_as_default() {
        let json = r#"{"spacing_m":2500.0,"max_distance_m":15000.0,"color":[255,100,50,128]}"#;
        let cfg: RangeCirclesConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.outline_color, default_range_circle_outline_color());
        assert_eq!(cfg.distance_labels, RangeCircleDistanceLabels::None);
        assert_eq!(cfg.line_width, default_range_circle_line_width());
        assert_eq!(cfg.outline_width, default_range_circle_outline_width());
        assert_eq!(cfg.text_size, default_range_circle_text_size());

        let json_null = r#"{"spacing_m":2500.0,"max_distance_m":15000.0,"color":[255,100,50,128],"outline_color":null}"#;
        let cfg_null: RangeCirclesConfig = serde_json::from_str(json_null).unwrap();
        assert_eq!(cfg_null.outline_color, default_range_circle_outline_color());
        assert_eq!(cfg_null.distance_labels, RangeCircleDistanceLabels::None);
        assert_eq!(cfg_null.line_width, default_range_circle_line_width());
        assert_eq!(cfg_null.outline_width, default_range_circle_outline_width());
        assert_eq!(cfg_null.text_size, default_range_circle_text_size());
    }

    #[test]
    fn range_circle_distance_label_formatting() {
        assert_eq!(
            RangeCircleDistanceLabels::None.format_distance(5000.0),
            None
        );
        assert_eq!(
            RangeCircleDistanceLabels::Metric.format_distance(5000.0),
            Some("5 km".to_string())
        );
        assert_eq!(
            RangeCircleDistanceLabels::Metric.format_distance(2500.0),
            Some("2.5 km".to_string())
        );
        assert_eq!(
            RangeCircleDistanceLabels::Customary.format_distance(5000.0),
            Some("3.11 mi".to_string())
        );
        assert_eq!(
            RangeCircleDistanceLabels::Both.format_distance(5000.0),
            Some("5 km (3.11 mi)".to_string())
        );
        assert_eq!(
            RangeCircleDistanceLabels::Both.format_distance(2500.0),
            Some("2.5 km (1.55 mi)".to_string())
        );
    }

    #[test]
    fn range_circle_distance_label_options_and_labels() {
        assert_eq!(
            RangeCircleDistanceLabels::ALL,
            [
                RangeCircleDistanceLabels::None,
                RangeCircleDistanceLabels::Metric,
                RangeCircleDistanceLabels::Customary,
                RangeCircleDistanceLabels::Both,
            ]
        );
        assert_eq!(RangeCircleDistanceLabels::None.label(), "None");
        assert_eq!(RangeCircleDistanceLabels::Metric.label(), "Metric");
        assert_eq!(RangeCircleDistanceLabels::Customary.label(), "US Customary");
        assert_eq!(RangeCircleDistanceLabels::Both.label(), "Both");

        let json_us: RangeCircleDistanceLabels = serde_json::from_str("\"us_customary\"").unwrap();
        assert_eq!(json_us, RangeCircleDistanceLabels::Customary);
        let json_cust: RangeCircleDistanceLabels = serde_json::from_str("\"customary\"").unwrap();
        assert_eq!(json_cust, RangeCircleDistanceLabels::Customary);
    }

    #[test]
    fn legacy_node_without_range_circles_deserializes_as_none() {
        let json = r#"{"id":1,"lat":1.0,"lon":2.0,"tx_power_dbm":null,
            "rx_sensitivity_dbm":null,"antenna_gain_dbi":null,
            "antenna_height_agl":null,"system_loss_db":null}"#;
        let node: NodeProfile = serde_json::from_str(json).unwrap();
        assert!(node.range_circles.is_none());
    }

    #[test]
    fn node_with_range_circles_round_trips() {
        let node = NodeProfile {
            id: 1,
            range_circles: Some(RangeCirclesConfig {
                spacing_m: 1000.0,
                max_distance_m: 5000.0,
                color: [0, 255, 0, 200],
                outline_color: [0, 0, 0, 255],
                distance_labels: RangeCircleDistanceLabels::Customary,
                line_width: 2.5,
                outline_width: 5.0,
                text_size: 16.0,
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&node).unwrap();
        let back: NodeProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(node.range_circles, back.range_circles);
    }

    #[test]
    fn node_groups_helpers_and_backward_compatible_round_trip() {
        let legacy = r#"{"id":1,"lat":45.0,"lon":-120.0,"tx_power_dbm":null,"rx_sensitivity_dbm":null,"antenna_gain_dbi":null,"antenna_height_agl":null,"system_loss_db":null}"#;
        let mut node: NodeProfile = serde_json::from_str(legacy).unwrap();
        assert!(node.groups.is_empty());
        assert!(
            serde_json::to_value(&node).unwrap().get("groups").is_none(),
            "empty groups omit the field for clean legacy diffs"
        );

        let before = node.clone();
        assert!(node.add_group("backbone"));
        assert!(!node.add_group("backbone"));
        assert!(node.add_group(" alpha "));
        assert_eq!(node.groups, vec!["alpha", "backbone"]);
        assert!(node.in_group("backbone"));
        assert!(!node.rf_properties_changed(&before));

        let json = serde_json::to_string(&node).unwrap();
        let loaded: NodeProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.groups, vec!["alpha", "backbone"]);

        assert!(node.remove_group("alpha"));
        assert!(!node.remove_group("alpha"));
        assert_eq!(node.groups, vec!["backbone"]);
        assert_eq!(NodeGroup::slug_id("County North #1!"), "county_north_1");
    }
}
