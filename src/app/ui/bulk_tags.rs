//! Tag vocabulary and pattern helpers for the bulk node importer.
//!
//! The importer turns pasted text into nodes by matching a pattern. Patterns
//! are written with `$tag` placeholders that expand into named regex capture
//! groups. Every field the node and system editors expose has a tag here, so a
//! spreadsheet row or a log line can carry a fully configured node instead of
//! only its coordinates.
//!
//! Everything in this module is pure: it maps text onto [`NodeProfile`] fields
//! and never touches the UI, so the vocabulary can be exercised in tests.

use crate::engine::ambient_noise::NoiseFloorMode;
use crate::graph::models::{HeightReference, MarkerIcon, NodeId, NodeProfile, NodeType};

/// Maximum prefix scanned on the UI thread when sampling headers, delimiters,
/// or large-paste previews. Background workers still parse the full text.
pub(crate) const UI_SAMPLE_MAX_BYTES: usize = 32 * 1024;

/// Returns a UTF-8-safe prefix of `text` of at most `max_bytes` bytes.
pub(crate) fn bounded_prefix(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

/// Counts physical lines in `text` (handling `\r\n`, `\n`, and `\r`) while polling `cancel`.
pub(crate) fn count_lines_cancellable(
    text: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<usize> {
    if text.is_empty() {
        return Some(0);
    }
    let bytes = text.as_bytes();
    let mut lines = 0usize;
    let mut i = 0usize;
    let last = bytes.len() - 1;
    while i < bytes.len() {
        if (i & 0xFFFF) == 0
            && cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return None;
        }
        match bytes[i] {
            b'\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    if i + 1 < last {
                        lines += 1;
                    }
                    i += 2;
                } else {
                    if i < last {
                        lines += 1;
                    }
                    i += 1;
                }
            }
            b'\n' => {
                if i < last {
                    lines += 1;
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    Some(lines + 1)
}

/// Signed decimal, matching the coordinate parser the importer has always used.
const NUMBER_RE: &str = r"[-+]?(?:\d+(?:\.\d+)?|\.\d+)";
/// Free text that stops at a field separator, a quote, or a line break.
/// Match the whole field even when this is the last tag in the pattern.
const TEXT_RE: &str = r#"[^,\r\n"'{}\]|]+"#;
/// Words people actually write in a spreadsheet's yes/no column.
const BOOL_RE: &str = r"(?i:true|false|yes|no|off|on|y|n|1|0)";
/// Uncaptured filler used to step over a column. Never crosses a line break,
/// so a run of skips cannot swallow the next record.
const SKIP_RE: &str = r"[^\r\n]*?";

/// Which part of a node's configuration a tag fills in. Groups exist so the
/// picker can lay the vocabulary out the way the node editor is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TagGroup {
    Position,
    Identity,
    Classification,
    Radio,
    Antenna,
    Coverage,
    Structure,
}

impl TagGroup {
    pub const ALL: [Self; 7] = [
        Self::Position,
        Self::Identity,
        Self::Classification,
        Self::Radio,
        Self::Antenna,
        Self::Coverage,
        Self::Structure,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Position => "Position",
            Self::Identity => "Identity",
            Self::Classification => "Classification",
            Self::Radio => "Radio",
            Self::Antenna => "Antenna",
            Self::Coverage => "Coverage",
            Self::Structure => "Structure",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Position => "Where the node sits. Latitude and longitude are required.",
            Self::Identity => "What the node is called.",
            Self::Classification => "How the node is treated by the map and by network analysis.",
            Self::Radio => {
                "Receiver and transmitter overrides, which take precedence over the assigned system."
            }
            Self::Antenna => "Antenna overrides, which take precedence over the assigned system.",
            Self::Coverage => "Per-node coverage calculation settings.",
            Self::Structure => "Placeholders that match text without capturing it.",
        }
    }
}

/// The fixed word lists a [`TagValue::Choice`] accepts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ChoiceSet {
    NodeType,
    MarkerIcon,
    HeightReference,
    NoiseFloorMode,
}

impl ChoiceSet {
    /// Accepted spellings, in the order they are offered to the user. Words
    /// containing spaces also match in a pattern with underscores in place of
    /// the spaces, so `post_office` and `post office` both land on the same
    /// icon. Once captured, hyphens and underscores are treated like spaces
    /// (see `normalize`), but the pattern regex itself only admits underscores.
    pub fn words(self) -> Vec<String> {
        match self {
            Self::NodeType => NodeType::ALL
                .iter()
                .map(|t| t.label().to_ascii_lowercase())
                .collect(),
            Self::MarkerIcon => MarkerIcon::ALL
                .iter()
                .map(|i| i.label().to_ascii_lowercase())
                .collect(),
            Self::HeightReference => ["ground", "agl", "dem", "surface", "ags", "dsm"]
                .iter()
                .map(|w| (*w).to_string())
                .collect(),
            Self::NoiseFloorMode => [
                "automatic",
                "auto",
                "modeled",
                "modeled only",
                "measured",
                "measured override",
            ]
            .iter()
            .map(|w| (*w).to_string())
            .collect(),
        }
    }
}

/// What a tag captures, which fixes both its regex and how the text is read
/// back into a [`NodeProfile`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TagValue {
    /// A signed decimal number.
    Number,
    /// Free text up to the next separator.
    Text,
    /// A yes/no word.
    Boolean,
    /// One of a fixed set of words.
    Choice(ChoiceSet),
    /// Matched but discarded.
    Skip,
}

impl TagValue {
    /// The regex fragment this value matches, without a capture group.
    fn body(self) -> String {
        match self {
            Self::Number => NUMBER_RE.to_string(),
            Self::Text => TEXT_RE.to_string(),
            Self::Boolean => BOOL_RE.to_string(),
            Self::Skip => SKIP_RE.to_string(),
            Self::Choice(set) => {
                // Longest first so a short word cannot shadow a longer one it
                // is a prefix of.
                let mut words: Vec<String> = Vec::new();
                for word in set.words() {
                    if word.contains(' ') {
                        words.push(word.replace(' ', "_"));
                    }
                    words.push(word);
                }
                words.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
                words.dedup();
                let alternatives: Vec<String> = words.iter().map(|w| regex::escape(w)).collect();
                format!("(?i:{})", alternatives.join("|"))
            }
        }
    }

    /// A short description of the accepted values, for the picker's tooltip.
    pub fn accepts(self) -> String {
        match self {
            Self::Number => "a number".to_string(),
            Self::Text => "text up to the next comma, quote, or line break".to_string(),
            Self::Boolean => "true/false, yes/no, on/off, y/n, or 1/0".to_string(),
            Self::Skip => "anything on the rest of the line".to_string(),
            Self::Choice(set) => set.words().join(", "),
        }
    }
}

/// One `$placeholder` the importer understands.
pub(crate) struct BulkTag {
    /// Canonical spelling, and the name of the regex capture group it becomes.
    pub name: &'static str,
    /// Alternative spellings, so patterns can be written with column headers.
    pub aliases: &'static [&'static str],
    pub group: TagGroup,
    /// Human-readable field name, matching the node editor's wording.
    pub label: &'static str,
    pub value: TagValue,
    /// Unit the captured number is interpreted in. Empty when unitless.
    pub unit: &'static str,
    pub help: &'static str,
    pub example: &'static str,
}

impl BulkTag {
    /// The placeholder as it is typed into a pattern.
    pub fn placeholder(&self) -> String {
        format!("${}", self.name)
    }

    /// The regex this tag expands into, capturing under [`Self::name`] unless
    /// the tag is a skip.
    fn capture_regex(&self) -> String {
        if matches!(self.value, TagValue::Skip) {
            self.value.body()
        } else {
            format!("(?P<{}>{})", self.name, self.value.body())
        }
    }

    /// A modern named capture group snippet for Regex mode, e.g. `(?<lat>...)`.
    pub fn named_capture_snippet(&self) -> String {
        if matches!(self.value, TagValue::Skip) {
            self.value.body()
        } else {
            format!("(?<{}>{})", self.name, self.value.body())
        }
    }

    /// Tooltip text for the picker: what the field is, what it accepts, and
    /// what a matching value looks like.
    pub fn tooltip(&self) -> String {
        let unit = if self.unit.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.unit)
        };
        let mut text = format!("{}{}\n{}", self.label, unit, self.help);
        text.push_str(&format!("\n\nAccepts: {}", self.value.accepts()));
        text.push_str(&format!("\nExample: {}", self.example));
        if !self.aliases.is_empty() {
            let aliases: Vec<String> = self.aliases.iter().map(|a| format!("${}", a)).collect();
            text.push_str(&format!("\nAlso written as: {}", aliases.join(", ")));
        }
        text
    }
}

/// Every tag the importer understands, in picker order.
pub(crate) const ALL_TAGS: &[BulkTag] = &[
    // ---- Position ----
    BulkTag {
        name: "lat",
        aliases: &["latitude"],
        group: TagGroup::Position,
        label: "Latitude",
        value: TagValue::Number,
        unit: "degrees",
        help: "Decimal degrees north of the equator. Required in every pattern.",
        example: "45.8383",
    },
    BulkTag {
        name: "lon",
        aliases: &["long", "longitude", "lng"],
        group: TagGroup::Position,
        label: "Longitude",
        value: TagValue::Number,
        unit: "degrees",
        help: "Decimal degrees east of the prime meridian. Required in every pattern.",
        example: "-120.333",
    },
    // ---- Identity ----
    BulkTag {
        name: "name",
        aliases: &["node_name", "site_name", "station_name"],
        group: TagGroup::Identity,
        label: "Name",
        value: TagValue::Text,
        unit: "",
        help: "Node name. Rows without one are numbered automatically.",
        example: "Beacon Ridge",
    },
    BulkTag {
        name: "shortname",
        aliases: &["short_name", "callsign"],
        group: TagGroup::Identity,
        label: "Short name",
        value: TagValue::Text,
        unit: "",
        help: "Abbreviated label drawn on the map. Left blank, one is derived from the name.",
        example: "BCNRDG",
    },
    BulkTag {
        name: "group",
        aliases: &["groups", "node_group", "node_groups"],
        group: TagGroup::Identity,
        label: "Group",
        value: TagValue::Text,
        unit: "",
        help: "Node group name(s) to assign this node to. Separate multiple groups with semicolons; missing groups are created automatically.",
        example: "Backbone;North",
    },
    // ---- Classification ----
    BulkTag {
        name: "node_type",
        aliases: &["type"],
        group: TagGroup::Classification,
        label: "Node type",
        value: TagValue::Choice(ChoiceSet::NodeType),
        unit: "",
        help: "Repeaters and users take part in link calculations; markers are map annotations only.",
        example: "Repeater",
    },
    BulkTag {
        name: "marker_icon",
        aliases: &["icon"],
        group: TagGroup::Classification,
        label: "Marker icon",
        value: TagValue::Choice(ChoiceSet::MarkerIcon),
        unit: "",
        help: "Symbol drawn for the node. Only used when the node type is Marker.",
        example: "Mountain",
    },
    BulkTag {
        name: "system",
        aliases: &["system_id"],
        group: TagGroup::Classification,
        label: "System",
        value: TagValue::Text,
        unit: "",
        help: "Name or ID of an existing system profile to assign. Values that match no system are reported instead of applied.",
        example: "GMRS Base",
    },
    BulkTag {
        name: "enabled",
        aliases: &[],
        group: TagGroup::Classification,
        label: "Enabled",
        value: TagValue::Boolean,
        unit: "",
        help: "Whether the node takes part in link and coverage calculations.",
        example: "yes",
    },
    BulkTag {
        name: "hidden",
        aliases: &[],
        group: TagGroup::Classification,
        label: "Hidden",
        value: TagValue::Boolean,
        unit: "",
        help: "Hide the node from the map and exclude it from coverage. An enabled node can still appear in network analysis.",
        example: "no",
    },
    BulkTag {
        name: "backbone",
        aliases: &["is_backbone"],
        group: TagGroup::Classification,
        label: "Backbone",
        value: TagValue::Boolean,
        unit: "",
        help: "Marks the node as a root, gateway, or hub. Network analysis measures reachability against this set.",
        example: "true",
    },
    BulkTag {
        name: "risk_group",
        aliases: &["risk_groups", "shared_risk_group"],
        group: TagGroup::Classification,
        label: "Shared risk groups",
        value: TagValue::Text,
        unit: "",
        help: "Failure domains the node belongs to, such as tower:beacon-tower. Separate several with semicolons.",
        example: "tower:beacon-tower;power:feed-2",
    },
    // ---- Radio ----
    BulkTag {
        name: "output_mhz",
        aliases: &[],
        group: TagGroup::Radio,
        label: "Repeater output",
        value: TagValue::Number,
        unit: "MHz",
        help: "Transmit frequency for the repeater record. Required for each row with repeater data.",
        example: "146.94",
    },
    BulkTag {
        name: "input_mhz",
        aliases: &[],
        group: TagGroup::Radio,
        label: "Repeater input",
        value: TagValue::Number,
        unit: "MHz",
        help: "Repeater receive frequency. Leave blank when using a signed offset.",
        example: "146.34",
    },
    BulkTag {
        name: "offset_mhz",
        aliases: &[],
        group: TagGroup::Radio,
        label: "Repeater offset",
        value: TagValue::Number,
        unit: "MHz",
        help: "Signed input minus output. Omit both input and offset for simplex.",
        example: "-0.6",
    },
    BulkTag {
        name: "ctcss",
        aliases: &[],
        group: TagGroup::Radio,
        label: "CTCSS",
        value: TagValue::Number,
        unit: "Hz",
        help: "Analog access tone in Hz. Choose only one access method per record.",
        example: "88.5",
    },
    BulkTag {
        name: "dcs",
        aliases: &[],
        group: TagGroup::Radio,
        label: "DCS",
        value: TagValue::Number,
        unit: "",
        help: "Access code in octal digits, with normal polarity.",
        example: "023",
    },
    BulkTag {
        name: "dmr_color",
        aliases: &[],
        group: TagGroup::Radio,
        label: "DMR color code",
        value: TagValue::Number,
        unit: "",
        help: "DMR color code from 0 to 15.",
        example: "1",
    },
    BulkTag {
        name: "p25_nac",
        aliases: &[],
        group: TagGroup::Radio,
        label: "P25 NAC",
        value: TagValue::Text,
        unit: "",
        help: "P25 network access code in hexadecimal from 000 to FFF.",
        example: "293",
    },
    BulkTag {
        name: "tx_power",
        aliases: &["tx_power_dbm", "power"],
        group: TagGroup::Radio,
        label: "TX power",
        value: TagValue::Number,
        unit: "dBm",
        help: "Transmit power override.",
        example: "30",
    },
    BulkTag {
        name: "rx_sensitivity",
        aliases: &["rx_sensitivity_dbm", "sensitivity"],
        group: TagGroup::Radio,
        label: "RX sensitivity",
        value: TagValue::Number,
        unit: "dBm",
        help: "Receiver sensitivity override.",
        example: "-121",
    },
    BulkTag {
        name: "noise_figure",
        aliases: &["receiver_noise_figure_db", "nf"],
        group: TagGroup::Radio,
        label: "Receiver noise figure",
        value: TagValue::Number,
        unit: "dB",
        help: "Conventional receiver noise figure override.",
        example: "6",
    },
    BulkTag {
        name: "noise_bandwidth",
        aliases: &["noise_equivalent_bandwidth_hz", "bandwidth"],
        group: TagGroup::Radio,
        label: "Noise-equivalent bandwidth",
        value: TagValue::Number,
        unit: "Hz",
        help: "Bandwidth the receiver's noise power is integrated over.",
        example: "125000",
    },
    BulkTag {
        name: "noise_floor_mode",
        aliases: &["noise_mode"],
        group: TagGroup::Radio,
        label: "Noise floor mode",
        value: TagValue::Choice(ChoiceSet::NoiseFloorMode),
        unit: "",
        help: "Choose modeled noise or a compatible measured floor. Automatic prefers a compatible measurement; a requested measurement with no match falls back to the model.",
        example: "modeled",
    },
    BulkTag {
        name: "equipment_id",
        aliases: &["equipment_configuration_id"],
        group: TagGroup::Radio,
        label: "Equipment configuration ID",
        value: TagValue::Text,
        unit: "",
        help: "Identifies the receiver, antenna, and feed-line setup so noise measurements can be matched to it.",
        example: "rtl-v3-yagi",
    },
    BulkTag {
        name: "system_loss",
        aliases: &["system_loss_db", "loss"],
        group: TagGroup::Radio,
        label: "System loss",
        value: TagValue::Number,
        unit: "dB",
        help: "Feed line, connector, and duplexer losses.",
        example: "2.5",
    },
    // ---- Antenna ----
    BulkTag {
        name: "antenna_gain",
        aliases: &["antenna_gain_dbi", "gain"],
        group: TagGroup::Antenna,
        label: "Antenna gain",
        value: TagValue::Number,
        unit: "dBi",
        help: "Antenna gain override.",
        example: "9",
    },
    BulkTag {
        name: "antenna_height",
        aliases: &["antenna_height_agl", "height", "height_m", "height_agl_m"],
        group: TagGroup::Antenna,
        label: "Antenna height",
        value: TagValue::Number,
        unit: "meters",
        help: "Antenna height above the chosen reference, in meters.",
        example: "18",
    },
    BulkTag {
        name: "antenna_height_ft",
        aliases: &["height_ft", "height_agl_ft"],
        group: TagGroup::Antenna,
        label: "Antenna height (feet)",
        value: TagValue::Number,
        unit: "feet",
        help: "Antenna height in feet, converted to meters on import. Use instead of $antenna_height, not alongside it.",
        example: "60",
    },
    BulkTag {
        name: "height_ref",
        aliases: &["antenna_height_reference", "height_reference"],
        group: TagGroup::Antenna,
        label: "Height reference",
        value: TagValue::Choice(ChoiceSet::HeightReference),
        unit: "",
        help: "Use surface for a mast height above the modeled roof or canopy, or ground for height above the selected terrain elevation. Omit this field to inherit the system's reference.",
        example: "surface",
    },
    BulkTag {
        name: "directional",
        aliases: &["antenna_directional"],
        group: TagGroup::Antenna,
        label: "Directional antenna",
        value: TagValue::Boolean,
        unit: "",
        help: "Whether gain is concentrated along the azimuth instead of radiated evenly.",
        example: "yes",
    },
    BulkTag {
        name: "azimuth",
        aliases: &["antenna_azimuth_deg", "bearing"],
        group: TagGroup::Antenna,
        label: "Antenna azimuth",
        value: TagValue::Number,
        unit: "degrees true",
        help: "Boresight heading relative to True North. Only meaningful on a directional antenna.",
        example: "247.5",
    },
    BulkTag {
        name: "azimuth_target",
        aliases: &["antenna_azimuth_target", "aim_at"],
        group: TagGroup::Antenna,
        label: "Azimuth locked to",
        value: TagValue::Text,
        unit: "",
        help: "Name of a node to keep the antenna aimed at. Overrides the azimuth and follows the target if it moves. Matches nodes already in the network as well as others in this import.",
        example: "Beacon Ridge",
    },
    BulkTag {
        name: "front_to_back",
        aliases: &["antenna_front_to_back_db", "fb_ratio"],
        group: TagGroup::Antenna,
        label: "Front-to-back ratio",
        value: TagValue::Number,
        unit: "dB",
        help: "How far the gain drops from the boresight to directly behind the antenna.",
        example: "20",
    },
    BulkTag {
        name: "tilt",
        aliases: &["antenna_elevation_deg", "downtilt"],
        group: TagGroup::Antenna,
        label: "Antenna tilt",
        value: TagValue::Number,
        unit: "degrees",
        help: "Mechanical or electrical tilt; negative values point below the horizon. Tilt affects modeled loss only when a vertical response is enabled or measured elevation cuts are used.",
        example: "-3",
    },
    // ---- Coverage ----
    BulkTag {
        name: "range_km",
        aliases: &["coverage_range_km"],
        group: TagGroup::Coverage,
        label: "Coverage range (km)",
        value: TagValue::Number,
        unit: "kilometers",
        help: "Set how far to check coverage from this site. Use one of $range_km, $range_m, or $range_mi.",
        example: "40",
    },
    BulkTag {
        name: "range_mi",
        aliases: &["coverage_range_mi"],
        group: TagGroup::Coverage,
        label: "Coverage range (miles)",
        value: TagValue::Number,
        unit: "miles",
        help: "Set how far to check coverage from this site. Use one of $range_mi, $range_m, or $range_km.",
        example: "25",
    },
    BulkTag {
        name: "range_m",
        aliases: &["coverage_range_m"],
        group: TagGroup::Coverage,
        label: "Coverage range (m)",
        value: TagValue::Number,
        unit: "meters",
        help: "Set how far to check coverage from this site. Use one of $range_m, $range_km, or $range_mi.",
        example: "40000",
    },
    BulkTag {
        name: "resolution",
        aliases: &["coverage_resolution_m", "resolution_m"],
        group: TagGroup::Coverage,
        label: "Coverage resolution",
        value: TagValue::Number,
        unit: "meters",
        help: "Requested coverage resolution in meters. Smaller values can add detail but increase calculation time.",
        example: "50",
    },
    BulkTag {
        name: "angular_resolution",
        aliases: &["coverage_angular_resolution_deg", "angular_res"],
        group: TagGroup::Coverage,
        label: "Angular resolution",
        value: TagValue::Number,
        unit: "degrees",
        help: "Angle between coverage radials. Smaller is slower and more detailed.",
        example: "1",
    },
    // ---- Structure ----
    BulkTag {
        name: "skip",
        aliases: &["ignore", "any"],
        group: TagGroup::Structure,
        label: "Skip a field",
        value: TagValue::Skip,
        unit: "",
        help: "Matches a column you do not want to import. Unlike the other tags it may be used as often as you like.",
        example: "$name, $skip, $lat, $lon",
    },
];

/// Looks a tag up by its canonical name.
pub(crate) fn tag_by_name(name: &str) -> Option<&'static BulkTag> {
    ALL_TAGS.iter().find(|tag| tag.name == name)
}

/// Looks a tag up by canonical name or alias, case-insensitively.
pub(crate) fn tag_by_name_or_alias(name: &str) -> Option<&'static BulkTag> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    ALL_TAGS.iter().find(|tag| {
        tag.name.eq_ignore_ascii_case(trimmed)
            || tag
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(trimmed))
    })
}

/// Resolves a regex named capture group to a capturable tag (excluding `$skip`).
pub(crate) fn resolve_named_capture(name: &str) -> Option<&'static BulkTag> {
    tag_by_name_or_alias(name).filter(|tag| !matches!(tag.value, TagValue::Skip))
}

/// Returns true if `pattern` contains at least one `$tag` or `${tag}` placeholder.
pub(crate) fn contains_known_tag(pattern: &str) -> bool {
    if !pattern.contains('$') {
        return false;
    }
    let tokens = placeholder_tokens();
    pattern.match_indices('$').any(|(idx, _)| {
        let rest = &pattern[idx..];
        tokens.iter().any(|(token, _)| rest.starts_with(token))
    })
}

/// Lowercases and collapses separators so `Post Office`, `post_office`, and
/// `post-office` compare equal.
fn normalize(text: &str) -> String {
    text.trim()
        .to_ascii_lowercase()
        .replace(['_', '-', '.'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every spelling that resolves to a tag, longest first so that scanning a
/// pattern never stops at a prefix of a longer tag (`$lon` inside `$long`).
fn placeholder_tokens() -> Vec<(String, &'static BulkTag)> {
    let mut tokens = Vec::new();
    for tag in ALL_TAGS {
        tokens.push((format!("${}", tag.name), tag));
        tokens.push((format!("${{{}}}", tag.name), tag));
        for alias in tag.aliases {
            tokens.push((format!("${}", alias), tag));
            tokens.push((format!("${{{}}}", alias), tag));
        }
    }
    tokens.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    tokens
}

/// Replaces every `$tag` in `pattern` with its capture group, returning the
/// expanded regex source alongside the tags that were used.
///
/// A `$` that starts no known tag is left alone, so hand-written regexes that
/// use `$` as an end-of-line anchor keep working.
pub(crate) fn expand_tags(pattern: &str) -> Result<(String, Vec<&'static str>), String> {
    let tokens = placeholder_tokens();
    let mut out = String::with_capacity(pattern.len() * 4);
    let mut used: Vec<&'static str> = Vec::new();
    let mut rest = pattern;

    while !rest.is_empty() {
        if rest.starts_with('$')
            && let Some((token, tag)) = tokens.iter().find(|(token, _)| rest.starts_with(token))
        {
            if !matches!(tag.value, TagValue::Skip) {
                if used.contains(&tag.name) {
                    return Err(format!(
                        "${} is used more than once. Each tag may appear only once in a pattern; use $skip for fields you do not want to import.",
                        tag.name
                    ));
                }
                used.push(tag.name);
            }
            out.push_str(&tag.capture_regex());
            rest = &rest[token.len()..];
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    Ok((out, used))
}

/// A tag value pulled off one matched record, kept as raw text so the preview
/// can show exactly what was captured.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedTagValue {
    /// Canonical name of the tag this came from.
    pub tag: &'static str,
    pub raw: String,
}

/// Lookups the importer needs to turn text into references to things that
/// already exist in the network.
pub(crate) struct TagContext<'a> {
    /// `(id, name)` for every system profile in the network.
    pub systems: &'a [(String, String)],
    /// `(name, id)` for every node an antenna may be aimed at, including the
    /// nodes about to be created by this import.
    pub nodes: &'a [(String, NodeId)],
    /// Normalized name -> first matching node, built on first use. A bulk import resolves one
    /// `$azimuth_target` per row, and scanning every node for each row is quadratic.
    node_index: std::cell::OnceCell<std::collections::HashMap<String, NodeId>>,
}

impl<'a> TagContext<'a> {
    pub(crate) fn new(systems: &'a [(String, String)], nodes: &'a [(String, NodeId)]) -> Self {
        Self {
            systems,
            nodes,
            node_index: std::cell::OnceCell::new(),
        }
    }
}

impl TagContext<'_> {
    /// Resolves a `$system` value onto a system ID, accepting either the ID or
    /// the display name, case-insensitively.
    fn resolve_system(&self, raw: &str) -> Option<String> {
        let wanted = normalize(raw);
        self.systems
            .iter()
            .find(|(id, _)| normalize(id) == wanted)
            .or_else(|| {
                self.systems
                    .iter()
                    .find(|(_, name)| normalize(name) == wanted)
            })
            .map(|(id, _)| id.clone())
    }

    /// Resolves an `$azimuth_target` value onto a node ID by name.
    fn resolve_node(&self, raw: &str) -> Option<NodeId> {
        let index = self.node_index.get_or_init(|| {
            let mut index = std::collections::HashMap::with_capacity(self.nodes.len());
            for (name, id) in self.nodes {
                // The first node with a name wins, as it did when this was a linear search.
                index.entry(normalize(name)).or_insert(*id);
            }
            index
        });
        index.get(&normalize(raw)).copied()
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match normalize(raw).as_str() {
        "true" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn parse_node_type(raw: &str) -> Option<NodeType> {
    let wanted = normalize(raw);
    NodeType::ALL
        .iter()
        .find(|t| normalize(t.label()) == wanted)
        .cloned()
}

fn parse_marker_icon(raw: &str) -> Option<MarkerIcon> {
    let wanted = normalize(raw);
    MarkerIcon::ALL
        .iter()
        .copied()
        .find(|i| normalize(i.label()) == wanted)
}

fn parse_height_reference(raw: &str) -> Option<HeightReference> {
    match normalize(raw).as_str() {
        "ground" | "agl" | "dem" => Some(HeightReference::Ground),
        "surface" | "ags" | "dsm" => Some(HeightReference::Surface),
        _ => None,
    }
}

fn parse_noise_floor_mode(raw: &str) -> Option<NoiseFloorMode> {
    match normalize(raw).as_str() {
        "automatic" | "auto" => Some(NoiseFloorMode::Automatic),
        "modeled" | "modeled only" => Some(NoiseFloorMode::ModeledOnly),
        "measured" | "measured override" => Some(NoiseFloorMode::MeasuredOverride),
        _ => None,
    }
}

/// Writes one captured value onto `node`.
///
/// Values that cannot be parsed or reference missing network items return an error so the caller
/// can report them rather than silently dropping cells (e.g. in Table Columns mode).
fn apply_tag(
    node: &mut NodeProfile,
    tag: &str,
    raw: &str,
    ctx: &TagContext<'_>,
) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(());
    }
    let parse_number = || {
        raw.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("not a valid number for ${tag}: \"{raw}\""))
    };
    let parse_positive = || {
        let value = parse_number()?;
        if value > 0.0 {
            Ok(value)
        } else {
            Err(format!("${tag} must be greater than 0: \"{raw}\""))
        }
    };

    match tag {
        "lat" | "lon" | "name" | "skip" => {}
        "shortname" => node.shortname = Some(raw.to_string()),
        "group" => {
            for part in raw.split(';') {
                node.add_group(part);
            }
        }
        "node_type" => {
            node.node_type =
                parse_node_type(raw).ok_or_else(|| format!("unknown node type \"{}\"", raw))?;
        }
        "marker_icon" => {
            node.marker_icon = Some(
                parse_marker_icon(raw).ok_or_else(|| format!("unknown marker icon \"{}\"", raw))?,
            );
        }
        "system" => {
            node.system_id = Some(
                ctx.resolve_system(raw)
                    .ok_or_else(|| format!("no system named \"{}\"", raw))?,
            );
        }
        "enabled" => {
            node.enabled =
                parse_bool(raw).ok_or_else(|| format!("not a yes/no value: \"{}\"", raw))?;
        }
        "hidden" => {
            node.hidden =
                parse_bool(raw).ok_or_else(|| format!("not a yes/no value: \"{}\"", raw))?;
        }
        "backbone" => {
            node.is_backbone =
                parse_bool(raw).ok_or_else(|| format!("not a yes/no value: \"{}\"", raw))?;
        }
        "risk_group" => {
            node.shared_risk_groups = raw
                .split(';')
                .map(str::trim)
                .filter(|group| !group.is_empty())
                .map(str::to_string)
                .collect();
        }
        "tx_power" => node.tx_power_dbm = Some(parse_number()?),
        "rx_sensitivity" => node.rx_sensitivity_dbm = Some(parse_number()?),
        "noise_figure" => node.receiver_noise_figure_db = Some(parse_number()?),
        "noise_bandwidth" => node.noise_equivalent_bandwidth_hz = Some(parse_number()?),
        "noise_floor_mode" => {
            node.noise_floor_mode = parse_noise_floor_mode(raw)
                .ok_or_else(|| format!("unknown noise floor mode \"{}\"", raw))?;
        }
        "equipment_id" => node.equipment_configuration_id = Some(raw.to_string()),
        "system_loss" => node.system_loss_db = Some(parse_number()?),
        "antenna_gain" => node.antenna_gain_dbi = Some(parse_number()?),
        "antenna_height" => node.antenna_height_agl = Some(parse_number()?),
        "antenna_height_ft" => node.antenna_height_agl = Some(parse_number()? * 0.3048),
        "height_ref" => {
            node.antenna_height_reference = Some(
                parse_height_reference(raw)
                    .ok_or_else(|| format!("unknown height reference \"{}\"", raw))?,
            );
        }
        "directional" => {
            node.antenna_directional =
                Some(parse_bool(raw).ok_or_else(|| format!("not a yes/no value: \"{}\"", raw))?);
        }
        "azimuth" => node.antenna_azimuth_deg = Some(parse_number()?.rem_euclid(360.0)),
        "azimuth_target" => {
            node.antenna_azimuth_target_id = Some(
                ctx.resolve_node(raw)
                    .ok_or_else(|| format!("no node named \"{}\" to aim at", raw))?,
            );
        }
        "front_to_back" => node.antenna_front_to_back_db = Some(parse_number()?),
        "tilt" => node.antenna_elevation_deg = parse_number()?,
        // A zero or negative range clears the override (`None`) so the node uses the network
        // default; the resolution tags below instead reject non-positive values.
        "range_km" => {
            let value = parse_number()?;
            node.coverage_range_m = (value > 0.0).then_some(value * 1000.0);
        }
        "range_mi" => {
            let value = parse_number()?;
            node.coverage_range_m = (value > 0.0).then_some(value * 1609.344);
        }
        "range_m" => {
            let value = parse_number()?;
            node.coverage_range_m = (value > 0.0).then_some(value);
        }
        "resolution" => node.coverage_resolution_m = parse_positive()?,
        "angular_resolution" => node.coverage_angular_resolution_deg = parse_positive()?,
        other => return Err(format!("unknown tag ${}", other)),
    }
    Ok(())
}

/// Applies every captured tag to `node`, returning one message per value that
/// could not be used. Values that fail are skipped; the rest still apply.
pub(crate) fn apply_tags(
    node: &mut NodeProfile,
    values: &[ParsedTagValue],
    ctx: &TagContext<'_>,
) -> Vec<String> {
    let mut problems = Vec::new();
    // Repeater columns form one record. Never retain a partial assignment
    // if the input and offset disagree or a code fails validation.
    let mut repeater = Vec::new();
    for value in values {
        if matches!(
            value.tag,
            "output_mhz" | "input_mhz" | "offset_mhz" | "ctcss" | "dcs" | "dmr_color" | "p25_nac"
        ) {
            if !value.raw.trim().is_empty() {
                repeater.push((value.tag, value.raw.as_str()));
            }
        } else if let Err(err) = apply_tag(node, value.tag, &value.raw, ctx) {
            problems.push(err);
        }
    }
    if !repeater.is_empty() {
        match crate::graph::repeater::Repeater::from_columns(&repeater) {
            Ok(r) => node.repeater = Some(r),
            Err(err) => problems.push(err),
        }
    }
    problems
}

/// Field separators the column picker can work with.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Delimiter {
    #[default]
    Comma,
    Tab,
    Semicolon,
    Pipe,
    Whitespace,
}

/// One parsed record from [`Delimiter::rows`], paired with its 1-based starting line number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DelimitedRow {
    pub line: usize,
    pub fields: Vec<String>,
}

/// Streaming record iterator for delimited and whitespace-separated text.
///
/// For explicit separators (`Comma`, `Tab`, `Semicolon`, `Pipe`), implements RFC 4180 quoting
/// while tolerating spaces outside quotes (e.g. `45.8, "Capitol Peak"`), CRLF/LF/CR line endings,
/// multiline quoted fields, and unquoted quotes such as DMS seconds (`45°57'10"N`).
pub(crate) struct DelimitedRowsIter<'a> {
    field_limit: usize,
    text: &'a str,
    delimiter: Delimiter,
    pos: usize,
    line: usize,
}

impl<'a> DelimitedRowsIter<'a> {
    pub(crate) fn limit_fields(mut self, limit: usize) -> Self {
        self.field_limit = limit;
        self
    }

    fn new(text: &'a str, delimiter: Delimiter) -> Self {
        Self {
            text: text.trim_start_matches('\u{feff}'),
            field_limit: usize::MAX,
            delimiter,
            pos: 0,
            line: 1,
        }
    }

    fn parse_separated_row(&mut self, sep: u8) -> Result<DelimitedRow, (usize, String)> {
        let bytes = self.text.as_bytes();
        let record_line = self.line;
        let mut fields = Vec::new();
        let is_hws = |b: u8| b == b' ' || (sep != b'\t' && b == b'\t');

        loop {
            if fields.len() >= self.field_limit {
                self.pos = bytes.len();
                return Err((
                    record_line,
                    format!(
                        "Line {record_line} exceeds the {} column limit.",
                        self.field_limit
                    ),
                ));
            }
            let raw_start = self.pos;
            let raw_line = self.line;
            let mut look = self.pos;
            while look < bytes.len() && is_hws(bytes[look]) {
                look += 1;
            }

            let field = if look < bytes.len() && bytes[look] == b'"' {
                let mut qpos = look + 1;
                let mut qline = self.line;
                let mut buf = String::new();
                let mut seg_start = qpos;
                let mut closed = false;

                while qpos < bytes.len() {
                    match bytes[qpos] {
                        b'"' => {
                            buf.push_str(&self.text[seg_start..qpos]);
                            if bytes.get(qpos + 1) == Some(&b'"') {
                                buf.push('"');
                                qpos += 2;
                                seg_start = qpos;
                            } else {
                                qpos += 1;
                                closed = true;
                                break;
                            }
                        }
                        b'\r' => {
                            buf.push_str(&self.text[seg_start..qpos]);
                            buf.push('\n');
                            qpos += if bytes.get(qpos + 1) == Some(&b'\n') {
                                2
                            } else {
                                1
                            };
                            qline += 1;
                            seg_start = qpos;
                        }
                        b'\n' => {
                            qpos += 1;
                            qline += 1;
                        }
                        _ => {
                            qpos += 1;
                        }
                    }
                }

                if !closed {
                    self.pos = bytes.len();
                    self.line = qline;
                    return Err((record_line, format!("Line {record_line}: unclosed quote")));
                }

                while qpos < bytes.len() && is_hws(bytes[qpos]) {
                    qpos += 1;
                }

                if qpos == bytes.len()
                    || bytes[qpos] == sep
                    || bytes[qpos] == b'\r'
                    || bytes[qpos] == b'\n'
                {
                    self.pos = qpos;
                    self.line = qline;
                    buf.trim().to_owned()
                } else {
                    // Non-whitespace followed a closing quote (e.g. `"Big" Peak`); treat the field
                    // as unquoted so literal quotes don't swallow the rest of the line.
                    self.pos = raw_start;
                    self.line = raw_line;
                    self.parse_unquoted_field(sep)
                }
            } else {
                self.parse_unquoted_field(sep)
            };

            fields.push(field);

            if self.pos < bytes.len() && bytes[self.pos] == sep {
                self.pos += 1;
            } else if self.pos < bytes.len() && bytes[self.pos] == b'\r' {
                self.pos += if bytes.get(self.pos + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                self.line += 1;
                break;
            } else if self.pos < bytes.len() && bytes[self.pos] == b'\n' {
                self.pos += 1;
                self.line += 1;
                break;
            } else {
                break;
            }
        }

        Ok(DelimitedRow {
            line: record_line,
            fields,
        })
    }

    fn parse_unquoted_field(&mut self, sep: u8) -> String {
        let bytes = self.text.as_bytes();
        let start = self.pos;
        while self.pos < bytes.len()
            && bytes[self.pos] != sep
            && bytes[self.pos] != b'\r'
            && bytes[self.pos] != b'\n'
        {
            self.pos += 1;
        }
        self.text[start..self.pos].trim().to_owned()
    }

    fn parse_whitespace_row(&mut self) -> DelimitedRow {
        let bytes = self.text.as_bytes();
        let record_line = self.line;
        let line_start = self.pos;
        while self.pos < bytes.len() && bytes[self.pos] != b'\r' && bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
        let line_str = &self.text[line_start..self.pos];
        if self.pos < bytes.len() && bytes[self.pos] == b'\r' {
            self.pos += if bytes.get(self.pos + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            self.line += 1;
        } else if self.pos < bytes.len() && bytes[self.pos] == b'\n' {
            self.pos += 1;
            self.line += 1;
        }
        DelimitedRow {
            line: record_line,
            fields: parse_whitespace_line(line_str, self.field_limit),
        }
    }
}

impl Iterator for DelimitedRowsIter<'_> {
    type Item = Result<DelimitedRow, (usize, String)>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.text.len() {
            let row = if let Some(sep) = self.delimiter.csv_separator() {
                self.parse_separated_row(sep)
            } else {
                let row = self.parse_whitespace_row();
                if row.fields.len() > self.field_limit {
                    return Some(Err((
                        row.line,
                        format!(
                            "Line {} exceeds the {} column limit.",
                            row.line, self.field_limit
                        ),
                    )));
                }
                Ok(row)
            };
            if let Ok(ref parsed) = row
                && parsed.fields.iter().all(String::is_empty)
            {
                continue;
            }
            return Some(row);
        }
        None
    }
}

/// Splits one whitespace-separated line while preserving double-quoted fields.
fn parse_whitespace_line(line: &str, limit: usize) -> Vec<String> {
    let mut fields = Vec::new();
    let mut i = 0;
    let len = line.len();
    while i < len && fields.len() <= limit {
        while i < len {
            let Some(ch) = line[i..].chars().next() else {
                break;
            };
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if i >= len {
            break;
        }
        if line.as_bytes()[i] == b'"' {
            let token_start = i;
            let mut j = i + 1;
            let mut buf = String::new();
            let mut closed = false;
            while j < len {
                if line.as_bytes()[j] == b'"' {
                    if line.as_bytes().get(j + 1) == Some(&b'"') {
                        buf.push('"');
                        j += 2;
                    } else {
                        j += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let Some(ch) = line.get(j..).and_then(|tail| tail.chars().next()) else {
                        break;
                    };
                    buf.push(ch);
                    j += ch.len_utf8();
                }
            }
            if closed && (j == len || line[j..].chars().next().is_some_and(char::is_whitespace)) {
                fields.push(buf.trim().to_owned());
                i = j;
                continue;
            }
            i = token_start;
        }
        let token_start = i;
        while i < len {
            let Some(ch) = line[i..].chars().next() else {
                break;
            };
            if ch.is_whitespace() {
                break;
            }
            i += ch.len_utf8();
        }
        fields.push(line[token_start..i].to_owned());
    }
    fields
}

impl Delimiter {
    pub const ALL: [Self; 5] = [
        Self::Comma,
        Self::Tab,
        Self::Semicolon,
        Self::Pipe,
        Self::Whitespace,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Comma => "Comma",
            Self::Tab => "Tab",
            Self::Semicolon => "Semicolon",
            Self::Pipe => "Pipe",
            Self::Whitespace => "Whitespace",
        }
    }

    /// The regex fragment written between two columns in a generated pattern.
    /// Each one tolerates padding spaces so hand-aligned tables still match.
    const fn joiner(self) -> &'static str {
        match self {
            // The importer already relaxes "comma space" into optional
            // whitespace, so the readable form is also the correct one.
            Self::Comma => ", ",
            Self::Tab => r"\t+",
            Self::Semicolon => r";\s*",
            Self::Pipe => r"\s*\|\s*",
            Self::Whitespace => r"\s+",
        }
    }

    /// Delimiters that follow CSV quoting and preserve empty cells.
    const fn csv_separator(self) -> Option<u8> {
        match self {
            Self::Comma => Some(b','),
            Self::Tab => Some(b'\t'),
            Self::Semicolon => Some(b';'),
            Self::Pipe => Some(b'|'),
            Self::Whitespace => None,
        }
    }

    pub(crate) fn rows<'a>(self, text: &'a str) -> DelimitedRowsIter<'a> {
        DelimitedRowsIter::new(text, self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DelimiterScore {
    header_score: u8,
    error_free: bool,
    consistency_pct: usize,
    consistent_rows: usize,
    capped_cols: usize,
    priority: usize,
}

/// Picks the separator that best structures the leading sample of `text`.
///
/// Samples up to 10 records within [`UI_SAMPLE_MAX_BYTES`] so multiline quoted headers are parsed
/// cleanly and ties favor Tab > Comma > Semicolon > Pipe (e.g. a CSV with `;`-separated groups).
/// Falls back to whitespace when no explicit delimiter yields multi-column records, and to comma
/// for empty text.
pub(crate) fn detect_delimiter(text: &str) -> Delimiter {
    let prefix = bounded_prefix(text, UI_SAMPLE_MAX_BYTES).trim_start_matches('\u{feff}');
    if prefix.trim().is_empty() {
        return Delimiter::Comma;
    }

    const CANDIDATES: [(Delimiter, usize); 4] = [
        (Delimiter::Tab, 3),
        (Delimiter::Comma, 2),
        (Delimiter::Semicolon, 1),
        (Delimiter::Pipe, 0),
    ];

    let mut best: Option<(DelimiterScore, Delimiter)> = None;
    for (delim, priority) in CANDIDATES {
        let mut ok_rows: Vec<Vec<String>> = Vec::new();
        let mut err_rows = 0usize;
        for row in delim.rows(prefix).take(10) {
            match row {
                Ok(parsed) => ok_rows.push(parsed.fields),
                Err(_) => err_rows += 1,
            }
        }
        if ok_rows.is_empty() {
            continue;
        }

        let mut counts: std::collections::BTreeMap<usize, usize> =
            std::collections::BTreeMap::new();
        for row in &ok_rows {
            if row.len() >= 2 {
                *counts.entry(row.len()).or_default() += 1;
            }
        }
        let Some((mode_cols, _)) = counts.into_iter().max_by_key(|&(cols, freq)| (freq, cols))
        else {
            continue;
        };

        let consistent_rows = ok_rows
            .iter()
            .filter(|row| {
                row.len() == mode_cols
                    || (row.len() > mode_cols && row[mode_cols..].iter().all(String::is_empty))
            })
            .count();
        let total_rows = (ok_rows.len() + err_rows).max(1);
        let consistency_pct = (consistent_rows * 100) / total_rows;

        let header_score = ok_rows
            .first()
            .map(|first| {
                let recognized: Vec<&str> = first
                    .iter()
                    .filter_map(|cell| guess_tag_for_header(cell))
                    .collect();
                if recognized.contains(&"lat") && recognized.contains(&"lon") {
                    2
                } else if recognized.len() >= 2 {
                    1
                } else {
                    0
                }
            })
            .unwrap_or(0);

        let score = DelimiterScore {
            header_score,
            error_free: err_rows == 0,
            consistency_pct,
            consistent_rows,
            capped_cols: mode_cols.min(16),
            priority,
        };
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, delim));
        }
    }

    best.map_or(Delimiter::Whitespace, |(_, delim)| delim)
}

/// The first line worth showing in the picker, ignoring blank ones.
pub(crate) fn first_data_line(text: &str) -> Option<&str> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .find(|line| !line.trim().is_empty())
}

/// Reads up to `max_rows` valid records from the leading bounded prefix of `text`.
pub(crate) fn sample_rows(text: &str, delim: Delimiter, max_rows: usize) -> Vec<Vec<String>> {
    if max_rows == 0 {
        return Vec::new();
    }
    let prefix = bounded_prefix(text, UI_SAMPLE_MAX_BYTES);
    let mut rows = Vec::new();
    for parsed in delim
        .rows(prefix)
        .take(max_rows.saturating_mul(4).max(16))
        .flatten()
    {
        rows.push(parsed.fields);
        if rows.len() >= max_rows {
            break;
        }
    }
    rows
}

/// True when `cell` parses as a finite decimal number or a geographic coordinate (including DMS).
pub(crate) fn cell_looks_numeric_or_coordinate(cell: &str) -> bool {
    let trimmed = cell.trim();
    !trimmed.is_empty()
        && (trimmed.parse::<f64>().is_ok_and(f64::is_finite)
            || crate::app::ui::coordinates::parse_single_coordinate(trimmed).is_ok())
}

/// Guesses whether a row is a header from its recognized labels and lack of numbers or coordinates.
pub(crate) fn looks_like_header(row: &[String]) -> bool {
    let tags: Vec<_> = row
        .iter()
        .filter_map(|cell| guess_tag_for_header(cell))
        .collect();
    (tags.contains(&"lat") && tags.contains(&"lon"))
        || (!row.is_empty()
            && row
                .iter()
                .all(|cell| !cell_looks_numeric_or_coordinate(cell)))
}

fn match_header_token(wanted: &str) -> Option<&'static str> {
    if let Some(tag) = ALL_TAGS
        .iter()
        .filter(|tag| !matches!(tag.value, TagValue::Skip))
        .find(|tag| {
            normalize(tag.name) == wanted
                || normalize(tag.label) == wanted
                || tag.aliases.iter().any(|alias| normalize(alias) == wanted)
        })
    {
        return Some(tag.name);
    }

    match wanted {
        "site" | "station" | "title" | "label" => Some("name"),
        "lat deg" | "lat dd" | "latitude deg" | "latitude dd" => Some("lat"),
        "lon deg" | "lon dd" | "lng deg" | "lng dd" | "long deg" | "long dd" | "longitude deg"
        | "longitude dd" => Some("lon"),
        _ => None,
    }
}

/// Matches a spreadsheet column heading against the tag vocabulary, so a
/// pasted CSV with headers arrives pre-tagged.
pub(crate) fn guess_tag_for_header(header: &str) -> Option<&'static str> {
    let wanted = normalize(header);
    if wanted.is_empty() {
        return None;
    }
    if let Some(tag) = match_header_token(&wanted) {
        return Some(tag);
    }

    let trimmed = header.trim();
    if trimmed.ends_with(')')
        && let Some(open) = trimmed.rfind('(')
    {
        let base = normalize(&trimmed[..open]);
        let unit = normalize(&trimmed[open + 1..trimmed.len() - 1]);
        if !base.is_empty() && !unit.is_empty() {
            if matches!(
                base.as_str(),
                "height" | "antenna height" | "height agl" | "antenna height agl"
            ) {
                if matches!(unit.as_str(), "ft" | "feet" | "foot") {
                    return Some("antenna_height_ft");
                }
                if matches!(unit.as_str(), "m" | "meter" | "meters" | "metre" | "metres") {
                    return Some("antenna_height");
                }
            }
            if matches!(base.as_str(), "range" | "coverage range") {
                if matches!(unit.as_str(), "mi" | "mile" | "miles") {
                    return Some("range_mi");
                }
                if matches!(
                    unit.as_str(),
                    "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres"
                ) {
                    return Some("range_km");
                }
                if matches!(unit.as_str(), "m" | "meter" | "meters" | "metre" | "metres") {
                    return Some("range_m");
                }
            }
            if matches!(
                unit.as_str(),
                "deg"
                    | "degree"
                    | "degrees"
                    | "dd"
                    | "dbm"
                    | "dbi"
                    | "db"
                    | "hz"
                    | "true"
                    | "degrees true"
                    | "deg true"
                    | "m"
                    | "meter"
                    | "meters"
                    | "metre"
                    | "metres"
                    | "ft"
                    | "feet"
                    | "km"
                    | "mi"
                    | "miles"
            ) {
                return match_header_token(&base);
            }
        }
    }

    None
}

/// Builds a pattern from a column-to-tag mapping.
///
/// Untagged columns become `$skip`, and trailing untagged columns are dropped
/// so the pattern stops at the last field the user actually wants.
pub(crate) fn build_pattern(columns: &[Option<&'static str>], delim: Delimiter) -> String {
    let Some(last_tagged) = columns.iter().rposition(Option::is_some) else {
        return String::new();
    };
    columns[..=last_tagged]
        .iter()
        .map(|assigned| match assigned {
            Some(tag) => format!("${}", tag),
            None => "$skip".to_string(),
        })
        .collect::<Vec<_>>()
        .join(delim.joiner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(systems: &'a [(String, String)], nodes: &'a [(String, NodeId)]) -> TagContext<'a> {
        TagContext::new(systems, nodes)
    }

    #[test]
    fn azimuth_targets_resolve_case_insensitively_and_the_first_duplicate_wins() {
        let nodes = vec![
            ("Beacon Ridge".to_string(), 7u32),
            ("beacon-ridge".to_string(), 9u32),
            ("Hill Top".to_string(), 3u32),
        ];
        let context = ctx(&[], &nodes);
        assert_eq!(context.resolve_node("  BEACON_RIDGE "), Some(7));
        assert_eq!(context.resolve_node("hill top"), Some(3));
        assert_eq!(context.resolve_node("nowhere"), None);
        assert_eq!(ctx(&[], &[]).resolve_node("anything"), None);
    }

    fn apply(tag: &'static str, raw: &str) -> (NodeProfile, Vec<String>) {
        let systems = vec![("Hilltop".to_string(), "Hilltop GMRS".to_string())];
        let nodes = vec![("Beacon Ridge".to_string(), 7u32)];
        let mut node = NodeProfile::default();
        let problems = apply_tags(
            &mut node,
            &[ParsedTagValue {
                tag,
                raw: raw.to_string(),
            }],
            &ctx(&systems, &nodes),
        );
        (node, problems)
    }

    #[test]
    fn repeater_tags_work_out_of_order_and_fail_as_a_group() {
        assert_eq!(guess_tag_for_header("Repeater output"), Some("output_mhz"));
        let mut node = NodeProfile::default();
        let mut tags = vec![
            ParsedTagValue {
                tag: "p25_nac",
                raw: "0xAbC".into(),
            },
            ParsedTagValue {
                tag: "offset_mhz",
                raw: "5".into(),
            },
            ParsedTagValue {
                tag: "output_mhz",
                raw: "445".into(),
            },
        ];
        assert!(apply_tags(&mut node, &tags, &ctx(&[], &[])).is_empty());
        let r = node.repeater.unwrap();
        assert_eq!(r.access, crate::graph::repeater::Access::P25(0xABC));
        assert_eq!(r.input_hz, 450_000_000);
        tags.push(ParsedTagValue {
            tag: "dcs",
            raw: "023".into(),
        });
        node.repeater = None;
        assert_eq!(apply_tags(&mut node, &tags, &ctx(&[], &[])).len(), 1);
        assert!(node.repeater.is_none());
    }

    #[test]
    fn every_tag_expands_to_a_buildable_regex() {
        for tag in ALL_TAGS {
            let (source, _) = expand_tags(&tag.placeholder())
                .unwrap_or_else(|e| panic!("${} failed to expand: {e}", tag.name));
            regex::Regex::new(&source)
                .unwrap_or_else(|e| panic!("${} produced an invalid regex: {e}", tag.name));
        }
    }

    #[test]
    fn tag_names_and_aliases_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for tag in ALL_TAGS {
            assert!(seen.insert(tag.name), "duplicate tag name ${}", tag.name);
            for alias in tag.aliases {
                assert!(seen.insert(*alias), "duplicate tag alias ${}", alias);
            }
        }
    }

    #[test]
    fn longer_tags_win_over_their_prefixes() {
        // Each of these starts with a shorter tag's spelling, so a naive
        // left-to-right replacement would stop early and leave a stray suffix.
        let (_, used) = expand_tags("$long $system_loss $height_ref $antenna_height_ft").unwrap();
        assert_eq!(
            used,
            vec!["lon", "system_loss", "height_ref", "antenna_height_ft"]
        );
    }

    #[test]
    fn repeating_a_tag_is_rejected() {
        let err = expand_tags("$lat, $lat").unwrap_err();
        assert!(err.contains("$lat"), "unexpected message: {err}");
    }

    #[test]
    fn skip_may_repeat() {
        let (_, used) = expand_tags("$skip, $lat, $skip, $lon").unwrap();
        assert_eq!(used, vec!["lat", "lon"]);
    }

    #[test]
    fn unknown_dollar_sequences_are_left_alone() {
        let (source, used) = expand_tags(r"\d+$").unwrap();
        assert_eq!(source, r"\d+$");
        assert!(used.is_empty());
    }

    #[test]
    fn feet_and_miles_convert_to_storage_units() {
        let (node, problems) = apply("antenna_height_ft", "100");
        assert!(problems.is_empty());
        assert!((node.antenna_height_agl.unwrap() - 30.48).abs() < 1e-9);

        let (node, problems) = apply("range_mi", "10");
        assert!(problems.is_empty());
        assert!((node.coverage_range_m.unwrap() - 16093.44).abs() < 1e-6);
    }

    #[test]
    fn choice_tags_accept_any_spelling() {
        assert_eq!(
            apply("height_ref", "DSM").0.antenna_height_reference,
            Some(HeightReference::Surface)
        );
        assert_eq!(
            apply("height_ref", "agl").0.antenna_height_reference,
            Some(HeightReference::Ground)
        );
        assert_eq!(
            apply("marker_icon", "post_office").0.marker_icon,
            Some(MarkerIcon::PostOffice)
        );
        assert_eq!(
            apply("marker_icon", "Post Office").0.marker_icon,
            Some(MarkerIcon::PostOffice)
        );
        assert_eq!(apply("node_type", "MARKER").0.node_type, NodeType::Marker);
        assert_eq!(
            apply("noise_floor_mode", "modeled only").0.noise_floor_mode,
            NoiseFloorMode::ModeledOnly
        );
    }

    #[test]
    fn boolean_tags_accept_common_spellings() {
        for word in ["true", "yes", "Y", "on", "1"] {
            assert!(
                apply("backbone", word).0.is_backbone,
                "{word} should be true"
            );
        }
        for word in ["false", "no", "N", "off", "0"] {
            let (node, _) = apply("enabled", word);
            assert!(!node.enabled, "{word} should be false");
        }
    }

    #[test]
    fn systems_resolve_by_id_or_by_name() {
        assert_eq!(
            apply("system", "hilltop").0.system_id.as_deref(),
            Some("Hilltop")
        );
        assert_eq!(
            apply("system", "Hilltop GMRS").0.system_id.as_deref(),
            Some("Hilltop")
        );
        let (node, problems) = apply("system", "Nowhere");
        assert_eq!(node.system_id, None);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("Nowhere"));
    }

    #[test]
    fn azimuth_targets_resolve_by_node_name() {
        assert_eq!(
            apply("azimuth_target", "beacon ridge")
                .0
                .antenna_azimuth_target_id,
            Some(7)
        );
        let (node, problems) = apply("azimuth_target", "Missing Hill");
        assert_eq!(node.antenna_azimuth_target_id, None);
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn risk_groups_split_on_semicolons() {
        let (node, _) = apply("risk_group", "tower:beacon; power:feed-2");
        assert_eq!(
            node.shared_risk_groups,
            vec!["tower:beacon", "power:feed-2"]
        );
    }

    #[test]
    fn azimuth_wraps_into_a_compass_bearing() {
        assert_eq!(apply("azimuth", "-90").0.antenna_azimuth_deg, Some(270.0));
        assert_eq!(apply("azimuth", "450").0.antenna_azimuth_deg, Some(90.0));
    }

    #[test]
    fn one_bad_value_does_not_stop_the_others() {
        let systems: Vec<(String, String)> = Vec::new();
        let nodes: Vec<(String, NodeId)> = Vec::new();
        let mut node = NodeProfile::default();
        let problems = apply_tags(
            &mut node,
            &[
                ParsedTagValue {
                    tag: "system",
                    raw: "Nope".to_string(),
                },
                ParsedTagValue {
                    tag: "tx_power",
                    raw: "33".to_string(),
                },
            ],
            &ctx(&systems, &nodes),
        );
        assert_eq!(problems.len(), 1);
        assert_eq!(node.tx_power_dbm, Some(33.0));
    }

    #[test]
    fn headers_map_onto_tags() {
        assert_eq!(guess_tag_for_header("Latitude"), Some("lat"));
        assert_eq!(
            guess_tag_for_header("antenna_height_agl"),
            Some("antenna_height")
        );
        assert_eq!(guess_tag_for_header("TX Power"), Some("tx_power"));
        assert_eq!(
            guess_tag_for_header("Front-to-back ratio"),
            Some("front_to_back")
        );
        assert_eq!(guess_tag_for_header("elevation profile"), None);
    }

    #[test]
    fn delimiters_are_detected_from_the_data() {
        assert_eq!(detect_delimiter("a,b,c\n1,2,3"), Delimiter::Comma);
        assert_eq!(detect_delimiter("a\tb\tc"), Delimiter::Tab);
        assert_eq!(detect_delimiter("a|b|c"), Delimiter::Pipe);
        assert_eq!(detect_delimiter("a b c"), Delimiter::Whitespace);
        assert_eq!(detect_delimiter(""), Delimiter::Comma);
    }

    #[test]
    fn header_rows_are_recognized() {
        assert!(looks_like_header(&[
            "name".into(),
            "lat".into(),
            "lon".into()
        ]));
        assert!(!looks_like_header(&[
            "Alpha".into(),
            "45.8".into(),
            "-120.3".into()
        ]));
        assert!(!looks_like_header(&[]));
    }

    #[test]
    fn generated_patterns_skip_and_stop_at_the_last_tag() {
        let columns = vec![Some("name"), None, Some("lat"), Some("lon"), None];
        assert_eq!(
            build_pattern(&columns, Delimiter::Comma),
            "$name, $skip, $lat, $lon"
        );
        assert_eq!(build_pattern(&[None, None], Delimiter::Comma), "");
    }

    #[test]
    fn group_tag_parses_single_and_semicolon_separated_groups() {
        let mut node = NodeProfile::default();
        let problems = apply_tags(
            &mut node,
            &[ParsedTagValue {
                tag: "group",
                raw: "Backbone; County North ; ;backbone".to_string(),
            }],
            &ctx(&[], &[]),
        );
        assert!(problems.is_empty());
        assert_eq!(node.groups, vec!["Backbone", "County North", "backbone"]);
        assert_eq!(guess_tag_for_header("Group"), Some("group"));
        assert_eq!(guess_tag_for_header("groups"), Some("group"));
    }

    #[test]
    fn utf8_bom_is_stripped_for_csv_rows_and_first_data_line() {
        let with_headers = "\u{feff}Name,Latitude,Longitude\nSite A,45.8,-120.3";
        assert_eq!(
            first_data_line(with_headers),
            Some("Name,Latitude,Longitude")
        );
        let rows = sample_rows(with_headers, Delimiter::Comma, 2);
        assert_eq!(rows[0], vec!["Name", "Latitude", "Longitude"]);
        assert_eq!(guess_tag_for_header(&rows[0][0]), Some("name"));

        let headerless = "\u{feff}45.8,-120.3";
        let rows = sample_rows(headerless, Delimiter::Comma, 2);
        assert_eq!(rows[0], vec!["45.8", "-120.3"]);
    }

    #[test]
    fn invalid_numeric_tag_values_report_problems() {
        let (node, problems) = apply("tx_power", "30 dBm");
        assert_eq!(node.tx_power_dbm, None);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("$tx_power"));

        let (node, problems) = apply("antenna_height", "N/A");
        assert_eq!(node.antenna_height_agl, None);
        assert_eq!(problems.len(), 1);

        let (node, problems) = apply("range_km", "40 km");
        assert_eq!(node.coverage_range_m, None);
        assert_eq!(problems.len(), 1);

        let (node, problems) = apply("range_km", "0");
        assert_eq!(node.coverage_range_m, None);
        assert!(problems.is_empty());

        let (node, problems) = apply("resolution", "0");
        assert_eq!(
            node.coverage_resolution_m,
            NodeProfile::default().coverage_resolution_m
        );
        assert_eq!(problems.len(), 1);

        let (node, problems) = apply("angular_resolution", "-2");
        assert_eq!(
            node.coverage_angular_resolution_deg,
            NodeProfile::default().coverage_angular_resolution_deg
        );
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn csv_rows_handle_spaces_around_quotes_multiline_cells_and_cr_endings() {
        let spaced = "Capitol Peak, 45.8, -120.3, \"Morgan Lee, Facilities\"\n\
                      \"Beacon Ridge\" , \"46.0\" , \"-121.0\" , \"Sam \"\"North\"\" Rivera\"";
        let rows: Vec<_> = Delimiter::Comma
            .rows(spaced)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].line, 1);
        assert_eq!(
            rows[0].fields,
            vec!["Capitol Peak", "45.8", "-120.3", "Morgan Lee, Facilities"]
        );
        assert_eq!(
            rows[1].fields,
            vec!["Beacon Ridge", "46.0", "-121.0", "Sam \"North\" Rivera"]
        );

        let multiline = "\"Site\nName\",Latitude,Longitude\rPeak A,45.8,-120.3\rPeak B,46.0,-121.0";
        let rows: Vec<_> = Delimiter::Comma
            .rows(multiline)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].line, 1);
        assert_eq!(rows[0].fields, vec!["Site\nName", "Latitude", "Longitude"]);
        assert_eq!(rows[1].line, 3);
        assert_eq!(rows[1].fields, vec!["Peak A", "45.8", "-120.3"]);
        assert_eq!(rows[2].line, 4);
        assert_eq!(rows[2].fields, vec!["Peak B", "46.0", "-121.0"]);
    }

    #[test]
    fn csv_rows_preserve_unquoted_quotes_and_report_unclosed_quotes() {
        let dms_and_literal = "Site A, 45°57'10\"N, 123°56'18\"W, 10\" dish\n\
                               \"Big\" Peak, 46.0, -121.0, spare";
        let rows: Vec<_> = Delimiter::Comma
            .rows(dms_and_literal)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].fields,
            vec!["Site A", "45°57'10\"N", "123°56'18\"W", "10\" dish"]
        );
        assert_eq!(
            rows[1].fields,
            vec!["\"Big\" Peak", "46.0", "-121.0", "spare"]
        );

        let unclosed = "Name,Lat,Lon\n\"Broken,45.8,-120.3";
        let results: Vec<_> = Delimiter::Comma.rows(unclosed).collect();
        assert_eq!(results.len(), 2);
        assert!(results[0].is_ok());
        let (line, msg) = results[1].as_ref().unwrap_err();
        assert_eq!(*line, 2);
        assert!(msg.contains("Line 2"), "unexpected error: {msg}");
    }

    #[test]
    fn whitespace_delimiter_preserves_quoted_fields() {
        let text =
            "\"Capitol Peak\" 45.8 -120.3 \"Morgan \"\"Facilities\"\"\"\nBeacon 46.0 -121.0 Sam";
        let rows: Vec<_> = Delimiter::Whitespace
            .rows(text)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].fields,
            vec!["Capitol Peak", "45.8", "-120.3", "Morgan \"Facilities\""]
        );
        assert_eq!(rows[1].fields, vec!["Beacon", "46.0", "-121.0", "Sam"]);
    }

    #[test]
    fn detect_delimiter_breaks_ties_and_handles_multiline_headers() {
        assert_eq!(
            detect_delimiter("45.8,-120.3,Backbone;North;West"),
            Delimiter::Comma
        );
        assert_eq!(
            detect_delimiter("Name\tLat\tLon\tNote\nPeak A\t45.8\t-120.3\tLee, Morgan"),
            Delimiter::Tab
        );
        assert_eq!(
            detect_delimiter("\"Site\nName\",Latitude,Longitude\nPeak A,45.8,-120.3"),
            Delimiter::Comma
        );
    }

    #[test]
    fn header_detection_ignores_dms_rows_and_matches_parenthetical_headers() {
        assert!(!looks_like_header(&[
            "Site A".into(),
            "45°57'10\"N".into(),
            "123°56'18\"W".into(),
        ]));
        assert_eq!(guess_tag_for_header("lng"), Some("lon"));
        assert_eq!(guess_tag_for_header("Site Name"), Some("name"));
        assert_eq!(
            guess_tag_for_header("height_agl_ft"),
            Some("antenna_height_ft")
        );
        assert_eq!(guess_tag_for_header("Latitude (deg)"), Some("lat"));
        assert_eq!(guess_tag_for_header("TX Power (dBm)"), Some("tx_power"));
        assert_eq!(
            guess_tag_for_header("Antenna Height (ft)"),
            Some("antenna_height_ft")
        );
        assert_eq!(
            guess_tag_for_header("Antenna Height (m)"),
            Some("antenna_height")
        );
    }
}
