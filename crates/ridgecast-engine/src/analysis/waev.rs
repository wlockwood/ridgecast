//! Import and compare receiver observations from the Waev RF dataset.

use crate::engine::ambient_noise::NoiseFloorExplanation;
use crate::engine::terrain::haversine_distance_m;
use crate::graph::link_results::PairOutcome;
use crate::graph::models::{DirectedLink, NodeId, NodeProfile};
use crate::graph::routing::MeshNetwork;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) const WAEV_ID_ATTRIBUTE: &str = "waev_id";
const FORMAT: &str = "waev-rf-dataset/1";
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_CAVEATS: usize = 32;
const MAX_CAVEAT_BYTES: usize = 1_024;
const MAX_AXIS_DAYS: usize = 3_660;
const MAX_DATE_BYTES: usize = 32;
mod matching;
pub use matching::{MAX_MATCH_METRES, station_matches, waev_id_from_public_key};

#[derive(Clone, Debug)]
pub struct Dataset {
    pub region: String,
    pub generated_at: String,
    pub prototype: bool,
    pub caveats: Vec<String>,
    pub link_dates: Vec<String>,
    pub node_count: usize,
    pub direction_count: usize,
    pub observer_count: usize,
    pub first_noise_date: Option<String>,
    pub last_noise_date: Option<String>,
    /// Link and noise records left out because they were malformed or
    /// contradicted another record; the rest of the file still loads.
    pub skipped_records: usize,
    nodes: BTreeMap<String, Station>,
    directions: BTreeMap<Direction, LinkObservation>,
    unresolved: BTreeMap<Direction, LinkObservation>,
    undirected: BTreeMap<Direction, Vec<LinkOrigin>>,
    map_stations: Vec<MapStation>,
    map_bounds: Option<(f64, f64, f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct MapStation {
    pub id: String,
    pub role: String,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Clone, Debug)]
struct Station {
    lat: f64,
    lon: f64,
    noise: Option<NoiseObservation>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Direction {
    source: String,
    target: String,
    channel: String,
}

#[derive(Clone, Copy)]
enum PeerPolicy {
    CatalogOnly,
    KeepUnlocated,
}

#[derive(Clone, Debug)]
struct LinkObservation {
    frequency_hz: u64,
    rssi: Option<f64>,
    snr: Option<f64>,
    evidence: String,
    observation_source: String,
    origins: Vec<LinkOrigin>,
}

/// Source fields for one contribution to a catalog observation.
#[derive(Clone, Debug)]
pub struct LinkOrigin {
    pub row: usize,
    pub rssi_field: Option<&'static str>,
    pub snr_field: Option<&'static str>,
}

/// The station order of an undirected pair is lexical and conveys no direction.
pub struct ObservedLink<'a> {
    pub stations: [&'a str; 2],
    pub channel: &'a str,
    pub directed: bool,
    pub conflicted: bool,
    pub rssi_dbm: Option<f64>,
    pub snr_db: Option<f64>,
    pub origins: &'a [LinkOrigin],
}

#[derive(Clone, Debug)]
struct NoiseObservation {
    dbm: f64,
    count: f64,
    days: usize,
}

#[derive(Deserialize)]
struct RawDataset {
    format: String,
    region: String,
    generated_at: String,
    #[serde(default)]
    prototype: bool,
    #[serde(default)]
    caveats: Vec<String>,
    axes: Axes,
    nodes: Vec<RawStation>,
}

#[derive(Deserialize)]
struct Axes {
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    noise: Vec<String>,
}

#[derive(Deserialize)]
struct RawStation {
    id: String,
    #[serde(default)]
    role: String,
    lat: f64,
    lon: f64,
    #[serde(default)]
    links: Vec<RawLink>,
    noise_dbm: Option<Vec<Option<f64>>>,
    noise_n: Option<Vec<Option<f64>>>,
}

#[derive(Deserialize)]
struct RawLink {
    p: String,
    ch: String,
    #[serde(default)]
    ev: String,
    #[serde(default)]
    src: String,
    tx_rssi: Option<f64>,
    tx_snr: Option<f64>,
    rx_rssi: Option<f64>,
    rx_snr: Option<f64>,
}

fn check_canceled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Waev analysis canceled.".into());
    }
    Ok(())
}

fn normalized_id(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 16 && value.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| value.to_ascii_uppercase())
}

fn valid_position(lat: f64, lon: f64) -> bool {
    (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
}

pub(super) fn channel_components(channel: &str) -> Option<(u64, u32, u8)> {
    let mut fields = channel.split(':');
    let frequency: u64 = fields.next()?.parse().ok()?;
    let bandwidth: u32 = fields.next()?.parse().ok()?;
    let spreading_factor: u8 = fields.next()?.parse().ok()?;
    (frequency > 0 && bandwidth > 0 && spreading_factor > 0 && fields.next().is_none()).then_some((
        frequency,
        bandwidth,
        spreading_factor,
    ))
}

fn observed_noise(
    station: &RawStation,
    day_count: usize,
) -> Result<Option<NoiseObservation>, String> {
    let (daily, counts) = match (&station.noise_dbm, &station.noise_n) {
        (None, None) => return Ok(None),
        (Some(daily), Some(counts)) if daily.len() == day_count && counts.len() == day_count => {
            (daily, counts)
        }
        _ => {
            return Err(format!(
                "Observer {} has noise arrays inconsistent with the noise date axis.",
                station.id
            ));
        }
    };
    let mut mean = 0.0;
    let mut weight = 0.0;
    let mut days = 0;
    for (dbm, count) in daily.iter().zip(counts) {
        if count.is_some_and(|value| value < 0.0) {
            return Err(format!(
                "Observer {} has a negative heartbeat weight.",
                station.id
            ));
        }
        if let (Some(value), Some(count)) = (dbm, count)
            && *count > 0.0
        {
            let total = weight + count;
            mean = mean * (weight / total) + value * (count / total);
            weight = total;
            days += 1;
        }
    }
    if !weight.is_finite() || !mean.is_finite() {
        return Err(format!(
            "Observer {} has an invalid weighted noise mean.",
            station.id
        ));
    }
    Ok((days > 0).then_some(NoiseObservation {
        dbm: mean,
        count: weight,
        days,
    }))
}

/// Merge a reading into its direction. Returns `false` when it contradicts a
/// reading already recorded, so the caller can drop the direction rather than
/// silently choosing one of the two values.
fn add_direction(
    directions: &mut BTreeMap<Direction, LinkObservation>,
    direction: Direction,
    incoming: LinkObservation,
) -> bool {
    use std::collections::btree_map::Entry;
    match directions.entry(direction) {
        Entry::Vacant(entry) => {
            entry.insert(incoming);
        }
        Entry::Occupied(mut entry) => {
            entry.get_mut().origins.extend(incoming.origins);
            let existing = entry.get();
            let disagrees =
                |a: Option<f64>, b: Option<f64>| matches!((a, b), (Some(a), Some(b)) if a != b);
            if disagrees(existing.rssi, incoming.rssi) || disagrees(existing.snr, incoming.snr) {
                return false;
            }
            let existing = entry.get_mut();
            existing.rssi = existing.rssi.or(incoming.rssi);
            existing.snr = existing.snr.or(incoming.snr);
            if existing.evidence.is_empty() {
                existing.evidence = incoming.evidence;
            }
            if existing.observation_source.is_empty() {
                existing.observation_source = incoming.observation_source;
            }
        }
    }
    true
}

impl Dataset {
    /// Heartbeat-weighted station aggregate. Its frequency and bandwidth
    /// are unknown, even when an associated link has a channel.
    pub(super) fn station_noise_dbm(&self, id: &str) -> Option<f64> {
        self.nodes.get(id)?.noise.as_ref().map(|noise| noise.dbm)
    }

    /// Includes unresolved and strength-free evidence omitted by the beta solver.
    pub fn observations(&self) -> impl Iterator<Item = ObservedLink<'_>> {
        let directed = self
            .directions
            .iter()
            .map(|(k, v)| (k, v, false))
            .chain(self.unresolved.iter().map(|(k, v)| (k, v, true)));
        directed
            .map(|(key, link, conflicted)| ObservedLink {
                stations: [&key.source, &key.target],
                channel: &key.channel,
                directed: true,
                conflicted,
                rssi_dbm: if conflicted { None } else { link.rssi },
                snr_db: if conflicted { None } else { link.snr },
                origins: &link.origins,
            })
            .chain(self.undirected.iter().map(|(key, origins)| ObservedLink {
                stations: [&key.source, &key.target],
                channel: &key.channel,
                directed: false,
                conflicted: false,
                rssi_dbm: None,
                snr_db: None,
                origins,
            }))
    }
    pub fn map_stations(&self) -> &[MapStation] {
        &self.map_stations
    }
    pub fn map_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        self.map_bounds
    }
    pub fn station_position(&self, id: &str) -> Option<(f64, f64)> {
        self.nodes.get(id).map(|station| (station.lat, station.lon))
    }
    pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Self, String> {
        check_canceled(cancel)?;
        let opened = || -> std::io::Result<File> {
            let file = File::open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
                return Err(std::io::Error::other(
                    "Select a regular Waev JSON file up to 32 MiB.",
                ));
            }
            Ok(file)
        };
        let read_error = |error| format!("Could not read {}: {error}", path.display());
        let mut file = opened().map_err(read_error)?.take(MAX_BYTES as u64 + 1);
        let mut bytes = Vec::new();
        let mut chunk = vec![0; 64 * 1024];
        loop {
            check_canceled(cancel)?;
            let read = file.read(&mut chunk).map_err(read_error)?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        if bytes.len() > MAX_BYTES {
            return Err("Waev JSON exceeds the 32 MiB input limit.".into());
        }
        Self::parse(&bytes, cancel)
    }

    fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Self, String> {
        check_canceled(cancel)?;
        let raw: RawDataset = serde_json::from_slice(bytes)
            .map_err(|error| format!("Could not parse Waev JSON: {error}"))?;
        Self::normalize(raw, cancel, PeerPolicy::CatalogOnly)
    }

    /// The field importer requires valid channel units and positions before
    /// preview. Legacy comparison still salvages files with malformed links.
    pub(super) fn parse_recording(
        reader: impl Read,
        cancel: &AtomicBool,
    ) -> Result<Self, (usize, &'static str)> {
        let mut raw: RawDataset = serde_json::from_reader(reader).map_err(|error| {
            (
                error.line().max(1),
                "Invalid Waev v1 JSON, required field or numeric value",
            )
        })?;
        let mut row = 0;
        let mut station_ids = HashSet::new();
        for (index, station) in raw.nodes.iter_mut().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err((index + 1, "Import canceled"));
            }
            if !valid_position(station.lat, station.lon) {
                return Err((index + 1, "Invalid Waev station coordinates in degrees"));
            }
            let Some(local) = normalized_id(&station.id) else {
                return Err((index + 1, "Invalid Waev station identifier"));
            };
            if !station_ids.insert(local.clone()) {
                return Err((index + 1, "Duplicate Waev station identifier"));
            }
            for link in &mut station.links {
                row += 1;
                if cancel.load(Ordering::Relaxed) {
                    return Err((row, "Import canceled"));
                }
                if normalized_id(&link.p).is_none_or(|id| id == local) {
                    return Err((row, "Invalid Waev peer or self-link"));
                }
                let Some((frequency, bandwidth, spreading_factor)) = channel_components(&link.ch)
                else {
                    return Err((
                        row,
                        "Expected Waev frequency Hz:bandwidth Hz:spreading factor",
                    ));
                };
                // Field evidence keys use the numeric tuple, independent of
                // leading zeros. Legacy comparison keeps its input spelling.
                link.ch = format!("{frequency}:{bandwidth}:{spreading_factor}");
            }
        }
        Self::normalize(raw, cancel, PeerPolicy::KeepUnlocated)
            .map_err(|_| (1, "Incompatible Waev v1 header or limits"))
    }

    fn normalize(raw: RawDataset, cancel: &AtomicBool, peers: PeerPolicy) -> Result<Self, String> {
        if raw.format != FORMAT {
            return Err(format!("This file is not a {FORMAT} export."));
        }
        if raw.region.len() > 256 || raw.generated_at.len() > 64 {
            return Err("Waev region or export timestamp exceeds the supported size.".into());
        }
        if raw.caveats.len() > MAX_CAVEATS
            || raw.caveats.iter().any(|text| text.len() > MAX_CAVEAT_BYTES)
        {
            return Err(format!(
                "Waev exports may include up to {MAX_CAVEATS} caveats of at most {MAX_CAVEAT_BYTES} bytes each."
            ));
        }
        if [&raw.axes.links, &raw.axes.noise].iter().any(|axis| {
            axis.len() > MAX_AXIS_DAYS || axis.iter().any(|date| date.len() > MAX_DATE_BYTES)
        }) {
            return Err("Waev date axis exceeds the supported size.".into());
        }
        let mut nodes = BTreeMap::new();
        let mut map_stations = Vec::with_capacity(raw.nodes.len());
        let mut map_bounds: Option<(f64, f64, f64, f64)> = None;
        let mut observer_count = 0;
        let mut skipped_records = 0;
        for station in &raw.nodes {
            check_canceled(cancel)?;
            let id = normalized_id(&station.id)
                .ok_or_else(|| "Waev station IDs must be 16 hexadecimal characters.".to_owned())?;
            if !valid_position(station.lat, station.lon) {
                return Err(format!("Waev station {id} has invalid coordinates."));
            }
            if station.role.len() > 64 {
                return Err(format!("Waev station {id} has an oversized role."));
            }
            map_bounds = Some(match map_bounds {
                None => (station.lon, station.lon, station.lat, station.lat),
                Some((w, e, s, n)) => (
                    w.min(station.lon),
                    e.max(station.lon),
                    s.min(station.lat),
                    n.max(station.lat),
                ),
            });
            // A malformed noise series loses only that observer's noise reading.
            let noise = observed_noise(station, raw.axes.noise.len()).unwrap_or_else(|_| {
                skipped_records += 1;
                None
            });
            map_stations.push(MapStation {
                id: id.clone(),
                role: station.role.clone(),
                lat: station.lat,
                lon: station.lon,
            });
            observer_count += usize::from(noise.is_some());
            let parsed = Station {
                lat: station.lat,
                lon: station.lon,
                noise,
            };
            if nodes.insert(id.clone(), parsed).is_some() {
                return Err(format!("Duplicate Waev station ID {id}."));
            }
        }

        let mut directions = BTreeMap::new();
        let mut undirected = BTreeMap::<Direction, Vec<LinkOrigin>>::new();
        let mut row = 0;
        let mut conflicted = std::collections::BTreeSet::new();
        for station in raw.nodes {
            let local = station.id.trim().to_ascii_uppercase();
            for link in station.links {
                check_canceled(cancel)?;
                row += 1;
                // The legacy comparison needs both catalog stations. Field
                // evidence may identify a peer without knowing its location.
                let peer = normalized_id(&link.p).filter(|id| {
                    id != &local
                        && (matches!(peers, PeerPolicy::KeepUnlocated) || nodes.contains_key(id))
                });
                let (Some(peer), Some((frequency_hz, _, _))) = (peer, channel_components(&link.ch))
                else {
                    skipped_records += 1;
                    continue;
                };
                if link.tx_rssi.is_none()
                    && link.rx_rssi.is_none()
                    && link.tx_snr.is_none()
                    && link.rx_snr.is_none()
                {
                    undirected
                        .entry(Direction {
                            source: (&local).min(&peer).clone(),
                            target: (&local).max(&peer).clone(),
                            channel: link.ch,
                        })
                        .or_default()
                        .push(LinkOrigin {
                            row,
                            rssi_field: None,
                            snr_field: None,
                        });
                    continue;
                }
                for (source, target, rssi, snr, rssi_key, snr_key) in [
                    (
                        &local,
                        &peer,
                        link.tx_rssi,
                        link.tx_snr,
                        "tx_rssi",
                        "tx_snr",
                    ),
                    (
                        &peer,
                        &local,
                        link.rx_rssi,
                        link.rx_snr,
                        "rx_rssi",
                        "rx_snr",
                    ),
                ] {
                    // The generic fields summarize the catalog link without a receiver direction.
                    if rssi.is_none() && snr.is_none() {
                        continue;
                    }
                    let direction = Direction {
                        source: source.clone(),
                        target: target.clone(),
                        channel: link.ch.clone(),
                    };
                    if !add_direction(
                        &mut directions,
                        direction.clone(),
                        LinkObservation {
                            frequency_hz,
                            rssi,
                            snr,
                            evidence: link.ev.clone(),
                            observation_source: link.src.clone(),
                            origins: vec![LinkOrigin {
                                row,
                                rssi_field: rssi.map(|_| rssi_key),
                                snr_field: snr.map(|_| snr_key),
                            }],
                        },
                    ) {
                        conflicted.insert(direction);
                    }
                }
            }
        }
        // Both ends reported different values: neither can be trusted.
        let mut unresolved = BTreeMap::new();
        for direction in conflicted {
            check_canceled(cancel)?;
            if let Some(observation) = directions.remove(&direction) {
                unresolved.insert(direction, observation);
            }
            skipped_records += 1;
        }
        check_canceled(cancel)?;
        // Validated against MAX_AXIS_DAYS before building the station index.
        let mut link_dates = raw.axes.links;
        link_dates.sort_unstable();
        check_canceled(cancel)?;
        map_stations.sort_unstable_by(|a, b| a.lat.total_cmp(&b.lat).then(a.id.cmp(&b.id)));
        check_canceled(cancel)?;
        Ok(Self {
            region: raw.region,
            generated_at: raw.generated_at,
            prototype: raw.prototype,
            caveats: raw.caveats,
            link_dates,
            node_count: nodes.len(),
            direction_count: directions.len(),
            observer_count,
            first_noise_date: raw.axes.noise.iter().min().cloned(),
            last_noise_date: raw.axes.noise.iter().max().cloned(),
            skipped_records,
            nodes,
            directions,
            unresolved,
            undirected,
            map_stations,
            map_bounds,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub matches: Vec<NodeMatch>,
    pub links: Vec<LinkRow>,
    pub noise: Vec<NoiseRow>,
    pub frequency_hz: u64,
    pub rssi_residuals: ResidualSummary,
    pub noise_residuals: ResidualSummary,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ResidualSummary {
    pub count: usize,
    pub median_db: Option<f64>,
    pub mean_absolute_db: Option<f64>,
}

impl ResidualSummary {
    fn from_pairs(
        pairs: impl Iterator<Item = (Option<f64>, Option<f64>)>,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let mut residuals = Vec::new();
        let mut mean_absolute = 0.0;
        for (observed, modeled) in pairs {
            check_canceled(cancel)?;
            if let Some((observed, modeled)) = observed.zip(modeled) {
                let delta = observed - modeled;
                if delta.is_finite() {
                    residuals.push(delta);
                    mean_absolute += (delta.abs() - mean_absolute) / residuals.len() as f64;
                }
            }
        }
        if residuals.is_empty() {
            return Ok(Self::default());
        }
        residuals.sort_unstable_by(f64::total_cmp);
        let count = residuals.len();
        let left = residuals[(count - 1) / 2];
        let right = residuals[count / 2];
        Ok(Self {
            count,
            median_db: Some(left.midpoint(right)),
            mean_absolute_db: Some(mean_absolute),
        })
    }
}

#[derive(Clone, Debug)]
pub struct NodeMatch {
    pub waev_id: String,
    pub lat: f64,
    pub lon: f64,
    pub status: MatchStatus,
    pub node_id: Option<NodeId>,
    pub node_name: Option<String>,
    pub distance_m: Option<f64>,
    pub candidates: Vec<MatchCandidate>,
}

#[derive(Clone, Debug)]
pub struct MatchCandidate {
    pub node_id: NodeId,
    pub node_name: String,
    pub distance_m: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchStatus {
    Explicit,
    Manual,
    Nearby,
    Review,
    Disabled,
    Ambiguous,
    Unmatched,
}

impl MatchStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Explicit => "Waev ID",
            Self::Manual => "Session match",
            Self::Nearby => "Mutual nearest",
            Self::Review => "Review nearby",
            Self::Disabled => "ID on disabled node",
            Self::Ambiguous => "Conflicting assignments",
            Self::Unmatched => "Unmatched",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LinkRow {
    pub source: String,
    pub target: String,
    pub channel: String,
    pub evidence: String,
    pub observation_source: String,
    pub observed_rssi_dbm: Option<f64>,
    pub observed_snr_db: Option<f64>,
    pub modeled_rsl_dbm: Option<f64>,
    pub modeled_snr_db: Option<f64>,
    pub status: LinkStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    Passing,
    BelowMargin,
    DifferentChannel,
    MissingNode,
    Pruned,
    Unavailable,
    Unknown,
}

impl LinkStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Passing => "Passes solve threshold",
            Self::BelowMargin => "Below solve threshold",
            Self::DifferentChannel => "Different center frequency",
            Self::MissingNode => "Unmatched endpoint",
            Self::Pruned => "Pruned by solver",
            Self::Unavailable => "Prediction unavailable",
            Self::Unknown => "No evaluated result",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NoiseRow {
    pub waev_id: String,
    pub observed_dbm: f64,
    pub heartbeat_weight: f64,
    pub contributing_days: usize,
    pub modeled_dbm: Option<f64>,
    pub effective_dbm: Option<f64>,
    pub modeled_bandwidth_hz: Option<f64>,
    pub noise_source: Option<&'static str>,
}

fn frequency_hz(mhz: f64) -> u64 {
    (mhz * 1_000_000.0).round() as u64
}

/// Center frequencies within this distance are the same channel. LoRa channels
/// are tens of kilohertz wide, so this absorbs rounding in a typed-in network
/// frequency without matching a neighboring channel.
const SAME_CHANNEL_TOLERANCE_HZ: u64 = 1_000;

fn same_channel(a_hz: u64, b_hz: u64) -> bool {
    a_hz.abs_diff(b_hz) <= SAME_CHANNEL_TOLERANCE_HZ
}

fn active_prediction<'a>(
    mesh: &'a MeshNetwork,
    cached: Option<&'a PairOutcome>,
    source: NodeId,
    target: NodeId,
) -> (LinkStatus, Option<&'a DirectedLink>) {
    match cached {
        Some(PairOutcome::Passing { link }) => (LinkStatus::Passing, Some(link)),
        Some(PairOutcome::BelowMargin { link }) => (LinkStatus::BelowMargin, Some(link)),
        Some(PairOutcome::Pruned { .. }) => (LinkStatus::Pruned, None),
        Some(PairOutcome::Unavailable { .. }) => (LinkStatus::Unavailable, None),
        None => mesh
            .directed_link(source, target)
            .map_or((LinkStatus::Unknown, None), |link| {
                (LinkStatus::Passing, Some(link))
            }),
    }
}

fn noise_row(
    id: &str,
    observed: &NoiseObservation,
    model: Option<&NoiseFloorExplanation>,
) -> NoiseRow {
    let modeled_dbm = model.and_then(|value| {
        let incomplete = matches!(
            value.atmospheric,
            Some(crate::engine::atmospheric::AtmosphericStatus::Unavailable { .. })
        );
        (!incomplete && value.modeled_noise_floor_dbm.is_finite())
            .then_some(value.modeled_noise_floor_dbm)
    });
    NoiseRow {
        waev_id: id.to_owned(),
        observed_dbm: observed.dbm,
        heartbeat_weight: observed.count,
        contributing_days: observed.days,
        modeled_dbm,
        effective_dbm: model.and_then(NoiseFloorExplanation::complete_noise_floor_dbm),
        modeled_bandwidth_hz: model
            .map(|value| value.noise_equivalent_bandwidth_hz)
            .filter(|value| value.is_finite() && *value > 0.0),
        noise_source: model.map(|value| value.noise_floor_source.label()),
    }
}

/// Match observations to nodes, optionally using a completed network solve for predictions.
pub fn compare(
    dataset: &Dataset,
    mesh: &MeshNetwork,
    receiver_noise: Option<&HashMap<NodeId, NoiseFloorExplanation>>,
    session_mappings: &HashMap<String, NodeId>,
    cancel: &AtomicBool,
) -> Result<Comparison, String> {
    check_canceled(cancel)?;
    let matches = station_matches(dataset.map_stations(), mesh, session_mappings, cancel)?;
    let mapped: HashMap<_, _> = matches
        .iter()
        .filter_map(|row| row.node_id.map(|id| (row.waev_id.as_str(), id)))
        .collect();
    let network_frequency = frequency_hz(mesh.frequency_mhz);
    let pair = |direction: &Direction| {
        Some((
            *mapped.get(direction.source.as_str())?,
            *mapped.get(direction.target.as_str())?,
        ))
    };
    let mut predictions = HashMap::new();
    if receiver_noise.is_some()
        && let Some(cache) = &mesh.network_link_cache
        && mesh.links_inputs.as_deref() == Some(cache.inputs.as_str())
    {
        let mut requested = HashSet::new();
        for (direction, observed) in &dataset.directions {
            check_canceled(cancel)?;
            if same_channel(observed.frequency_hz, network_frequency)
                && let Some(ids) = pair(direction)
            {
                requested.insert(ids);
            }
        }
        // Only index relevant pairs. A resumed solve may have multiple records
        // for a pair, with the last record reflecting the latest attempt.
        for entry in cache.records().rev() {
            if requested.is_empty() {
                break;
            }
            check_canceled(cancel)?;
            let ids = (entry.source, entry.target);
            if requested.remove(&ids) {
                predictions.insert(ids, &entry.outcome);
            }
        }
    }
    let mut links = Vec::with_capacity(dataset.direction_count);
    for (direction, observed) in &dataset.directions {
        check_canceled(cancel)?;
        let (mut status, model) = if !same_channel(observed.frequency_hz, network_frequency) {
            (LinkStatus::DifferentChannel, None)
        } else if let Some((source, target)) = pair(direction) {
            if receiver_noise.is_some() {
                active_prediction(
                    mesh,
                    predictions.get(&(source, target)).copied(),
                    source,
                    target,
                )
            } else {
                (LinkStatus::Unknown, None)
            }
        } else {
            (LinkStatus::MissingNode, None)
        };
        let modeled_rsl_dbm = model
            .map(|link| link.rsl_dbm)
            .filter(|value| value.is_finite());
        let modeled_snr_db = model
            .map(|link| link.snr_db)
            .filter(|value| value.is_finite());
        if model.is_some() && modeled_rsl_dbm.is_none() && modeled_snr_db.is_none() {
            status = LinkStatus::Unavailable;
        }
        links.push(LinkRow {
            source: direction.source.clone(),
            target: direction.target.clone(),
            channel: direction.channel.clone(),
            evidence: observed.evidence.clone(),
            observation_source: observed.observation_source.clone(),
            observed_rssi_dbm: observed.rssi,
            observed_snr_db: observed.snr,
            modeled_rsl_dbm,
            modeled_snr_db,
            status,
        });
    }
    let mut noise = Vec::with_capacity(dataset.observer_count);
    for (id, station) in &dataset.nodes {
        check_canceled(cancel)?;
        if let Some(observed) = &station.noise {
            let model = mapped
                .get(id.as_str())
                .and_then(|node| receiver_noise?.get(node))
                .filter(|value| same_channel(frequency_hz(value.frequency_mhz), network_frequency));
            noise.push(noise_row(id, observed, model));
        }
    }
    let rssi_residuals = ResidualSummary::from_pairs(
        links
            .iter()
            .map(|row| (row.observed_rssi_dbm, row.modeled_rsl_dbm)),
        cancel,
    )?;
    let noise_residuals = ResidualSummary::from_pairs(
        noise
            .iter()
            .map(|row| (Some(row.observed_dbm), row.modeled_dbm)),
        cancel,
    )?;
    Ok(Comparison {
        matches,
        links,
        noise,
        frequency_hz: network_frequency,
        rssi_residuals,
        noise_residuals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_stations_are_available_for_map_preview_without_comparison() {
        let data = parse_fixture();
        let stations = data.map_stations();
        assert_eq!(stations.len(), 2);
        assert_eq!(stations[0].id, A);
        assert_eq!(stations[0].lat, 47.0);
        assert_eq!(stations[1].id, B);
    }
    use crate::graph::link_results::{
        NetworkLinkCache, PairOutcome, PairRecord, UnavailableReason,
    };
    use crate::graph::models::{DirectedLink, NodeProfile};

    const A: &str = "000000000000000A";
    const B: &str = "000000000000000B";

    fn fixture() -> serde_json::Value {
        serde_json::json!({
            "format": "waev-rf-dataset/1",
            "region": "test",
            "generated_at": "2026-12-02T06:39:16Z",
            "axes": { "noise": ["2026-11-29", "2026-11-30", "2026-12-01"] },
            "nodes": [{
                "id": A, "lat": 47.0, "lon": -122.0,
                "noise_dbm": [-100, null, -90], "noise_n": [1, null, 3],
                "links": [
                    {"p":B,"ch":"910525000:62500:7","tx_rssi":-90,"rx_snr":3,"rssi":-60},
                    {"p":B,"ch":"910546000:62500:7","tx_rssi":-85}
                ]
            }, {
                "id": B, "lat": 47.01, "lon": -122.0,
                "links": [{"p":A,"ch":"910525000:62500:7","rx_rssi":-90,"tx_snr":3}]
            }]
        })
    }

    fn parse_fixture() -> Dataset {
        Dataset::parse(
            &serde_json::to_vec(&fixture()).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn waev_link_date_sort_is_bounded_and_cancellable_without_links() {
        let mut value = fixture();
        value["nodes"] = serde_json::json!([]);
        value["axes"]["links"] = serde_json::json!(vec!["2026-01-01"; MAX_AXIS_DAYS + 1]);
        let error = Dataset::parse(
            &serde_json::to_vec(&value).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.contains("date axis"));
        value["axes"]["links"] = serde_json::json!(["2026-01-02", "2026-01-01"]);
        let raw = serde_json::from_value(value).unwrap();
        let error =
            Dataset::normalize(raw, &AtomicBool::new(true), PeerPolicy::KeepUnlocated).unwrap_err();
        assert!(error.contains("canceled"));
    }

    #[test]
    fn link_date_extent_does_not_depend_on_source_order() {
        let mut input = fixture();
        input["axes"]["links"] = serde_json::json!(["2026-12-01", "2026-11-28", "2026-11-30"]);
        let data = Dataset::parse(
            &serde_json::to_vec(&input).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            data.link_dates.first().map(String::as_str),
            Some("2026-11-28")
        );
        assert_eq!(
            data.link_dates.last().map(String::as_str),
            Some("2026-12-01")
        );
    }

    #[test]
    fn weighted_noise_and_explicit_direction_compare_against_current_evidence() {
        let data = parse_fixture();
        assert!(!data.prototype);
        assert!(data.caveats.is_empty());
        assert!(data.link_dates.is_empty());
        let mut mesh = MeshNetwork::new();
        let mut a = NodeProfile {
            id: 1,
            lat: 47.0,
            lon: -122.0,
            ..Default::default()
        };
        a.attributes
            .insert(WAEV_ID_ATTRIBUTE.to_owned(), A.to_lowercase());
        mesh.add_node(a);
        mesh.add_node(NodeProfile {
            id: 2,
            lat: 47.01,
            lon: -122.0,
            ..Default::default()
        });
        let input = "a".repeat(64);
        let mut cache = NetworkLinkCache::new(input.clone(), -10.0);
        cache.append(vec![PairRecord {
            source: 1,
            target: 2,
            outcome: PairOutcome::evaluated(
                DirectedLink {
                    source_id: 1,
                    target_id: 2,
                    rsl_dbm: -105.0,
                    snr_db: -12.0,
                    path_loss_db: 122.0,
                    receiver_noise: None,
                    provenance: Default::default(),
                },
                -10.0,
            ),
        }]);
        mesh.links_inputs = Some(input);
        mesh.network_link_cache = Some(cache);
        let empty = HashMap::new();
        let cancel = AtomicBool::new(false);
        let suggested = compare(&data, &mesh, None, &HashMap::new(), &cancel).unwrap();
        assert_eq!(suggested.matches[1].status, MatchStatus::Nearby);
        assert_eq!(suggested.matches[1].node_id, None);
        assert_eq!(suggested.matches[1].candidates[0].node_id, 2);
        let result = compare(
            &data,
            &mesh,
            Some(&empty),
            &HashMap::from([(B.to_owned(), 2)]),
            &cancel,
        )
        .unwrap();
        assert_eq!(result.links.len(), 3);
        let forward = &result.links[0];
        assert_eq!((forward.source.as_str(), forward.target.as_str()), (A, B));
        assert_eq!(forward.observed_rssi_dbm, Some(-90.0));
        assert_eq!(forward.modeled_rsl_dbm, Some(-105.0));
        assert_eq!(forward.status, LinkStatus::BelowMargin);
        assert_eq!(result.links[1].status, LinkStatus::DifferentChannel);
        assert_eq!(result.links[2].observed_snr_db, Some(3.0));
        assert_eq!(result.links[2].status, LinkStatus::Unknown);
        assert_eq!(result.noise[0].observed_dbm, -92.5);
        assert_eq!(result.noise[0].contributing_days, 2);
        assert_eq!(result.rssi_residuals.count, 1);
        assert_eq!(result.rssi_residuals.median_db, Some(15.0));
        assert_eq!(result.rssi_residuals.mean_absolute_db, Some(15.0));
        assert_eq!(result.noise_residuals.count, 0);
        assert_eq!(result.noise_residuals.median_db, None);

        let matches_only = compare(
            &data,
            &mesh,
            None,
            &HashMap::from([(B.to_owned(), 2)]),
            &cancel,
        )
        .unwrap();
        assert_eq!(matches_only.matches[1].node_id, Some(2));
        assert_eq!(matches_only.links[0].status, LinkStatus::Unknown);
        assert_eq!(matches_only.links[0].modeled_rsl_dbm, None);
        assert_eq!(matches_only.links[0].observed_rssi_dbm, Some(-90.0));

        mesh.links_inputs = Some("b".repeat(64));
        let stale = compare(
            &data,
            &mesh,
            Some(&empty),
            &HashMap::from([(B.to_owned(), 2)]),
            &cancel,
        )
        .unwrap();
        assert_eq!(stale.links[0].status, LinkStatus::Unknown);
        assert_eq!(stale.links[0].modeled_rsl_dbm, None);
    }

    #[test]
    fn residual_summary_preserves_sign_and_skips_unpaired_or_nonfinite_values() {
        let stats = ResidualSummary::from_pairs(
            [
                (Some(-85.0), Some(-90.0)),
                (Some(-95.0), Some(-94.0)),
                (Some(-80.0), None),
                (None, Some(-90.0)),
                (Some(f64::NAN), Some(-90.0)),
            ]
            .into_iter(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(stats.count, 2);
        assert_eq!(stats.median_db, Some(2.0));
        assert_eq!(stats.mean_absolute_db, Some(3.0));
    }

    #[test]
    fn one_ridgecast_radio_cannot_match_two_waev_stations() {
        let data = parse_fixture();
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            lat: 47.0,
            lon: -122.0,
            ..Default::default()
        });
        let result = compare(
            &data,
            &mesh,
            None,
            &HashMap::from([(A.to_owned(), 1), (B.to_owned(), 1)]),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            result
                .matches
                .iter()
                .all(|row| row.status == MatchStatus::Ambiguous && row.node_id.is_none())
        );
    }

    #[test]
    fn incomplete_cache_evidence_blocks_a_provisional_passing_link() {
        let mut mesh = MeshNetwork::new();
        for id in [1, 2] {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 120.0,
            snr_db: -2.0,
            rsl_dbm: -99.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let incomplete = PairOutcome::Unavailable {
            reason: UnavailableReason::IncompleteData,
        };
        let (status, prediction) = active_prediction(&mesh, Some(&incomplete), 1, 2);
        assert_eq!(status, LinkStatus::Unavailable);
        assert!(prediction.is_none());
        assert_eq!(active_prediction(&mesh, None, 1, 2).0, LinkStatus::Passing);
    }

    #[test]
    fn usable_measured_override_does_not_make_an_incomplete_modeled_floor_comparable() {
        use crate::engine::ambient_noise::{
            AmbientNoiseConfig, LandCoverAreaHistogram, NoiseFloorInput, NoiseFloorMode,
            NoiseFloorSource, calculate_noise_floor,
        };
        let mut explanation = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 62_500.0,
                equipment_configuration_id: "fixture",
                mode: NoiseFloorMode::Automatic,
                measurements: &[],
                local: &LandCoverAreaHistogram::default(),
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        );
        let data = parse_fixture();
        let observation = data.nodes[A].noise.as_ref().unwrap();
        assert!(
            noise_row(A, observation, Some(&explanation))
                .modeled_dbm
                .is_some()
        );
        explanation.atmospheric =
            Some(crate::engine::atmospheric::AtmosphericStatus::Unavailable {
                reason: "Missing fixture coordinates".into(),
            });
        explanation.noise_floor_source = NoiseFloorSource::MeasuredOverride;
        explanation.effective_noise_floor_dbm = -101.0;
        let row = noise_row(A, observation, Some(&explanation));
        assert_eq!(row.modeled_dbm, None);
        assert_eq!(row.effective_dbm, Some(-101.0));
        explanation.effective_noise_floor_dbm = f64::NAN;
        assert_eq!(
            noise_row(A, observation, Some(&explanation)).effective_dbm,
            None
        );
    }

    #[test]
    fn conflicting_reciprocal_readings_drop_the_direction_instead_of_choosing_one() {
        let clean = Dataset::parse(
            &serde_json::to_vec(&fixture()).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut value = fixture();
        value["nodes"][1]["links"][0]["rx_rssi"] = (-88).into();
        let data = Dataset::parse(
            &serde_json::to_vec(&value).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(data.direction_count + 1, clean.direction_count);
        assert_eq!(data.skipped_records, 1);
    }

    #[test]
    fn malformed_link_records_are_skipped_and_counted() {
        let mut value = fixture();
        value["nodes"][0]["links"][0]["ch"] = "not-a-channel".into();
        value["axes"].as_object_mut().unwrap().remove("noise");
        let data = Dataset::parse(
            &serde_json::to_vec(&value).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(data.skipped_records >= 1);
    }

    #[test]
    fn channel_match_tolerates_rounding_but_not_a_neighboring_channel() {
        assert!(same_channel(910_525_000, 910_525_001));
        assert!(same_channel(910_525_000, 910_524_400));
        assert!(!same_channel(910_525_000, 910_587_500));
    }

    #[test]
    fn oversized_provenance_is_reported_instead_of_silently_truncated() {
        let mut value = fixture();
        value["caveats"] = serde_json::json!(["x".repeat(MAX_CAVEAT_BYTES + 1)]);
        let error = Dataset::parse(
            &serde_json::to_vec(&value).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.contains("caveats"));
    }

    #[test]
    fn synthetic_example_preserves_all_directional_measurements() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join("tests/fixtures/waev-directional.json");
        let data = Dataset::load(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            (data.node_count, data.direction_count, data.observer_count),
            (2, 2, 1)
        );
        assert_eq!(data.skipped_records, 0);
        assert_eq!(data.map_stations().len(), 2);
        let observations: Vec<_> = data
            .directions
            .iter()
            .map(|(d, reading)| (d.source.as_str(), d.target.as_str(), reading.rssi))
            .collect();
        assert_eq!(observations, [(A, B, Some(-91.0)), (B, A, Some(-82.0))]);
        assert!(
            data.map_stations()
                .iter()
                .any(|s| s.id == A && s.role == "observer")
        );
        assert_eq!(data.station_position(A), Some((47.0, -122.0)));
        assert!(data.prototype);
        assert_eq!(data.link_dates, ["2026-01-01", "2026-01-02"]);
        assert!(
            data.caveats
                .iter()
                .any(|text| text.contains("lower assurance"))
        );
    }
}
