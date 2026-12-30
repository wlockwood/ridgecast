//! Field recording preview for a cancellable worker. The caller owns an
//! immutable, size-limited snapshot and decides whether to accept the result.
//!
//! # RidgeCast field CSV v1
//!
//! Comma-separated UTF-8, header first, columns in any order. Empty means
//! unknown. IDs are opaque and case sensitive. One unique `event_id` per
//! event in this recording, including separate reports by separate receivers.
//! Repeated IDs must have identical decoded fields. Source identity is the
//! SHA-256 of the original bytes. Row numbers count records from 1 (header).
//!
//! ```text
//! event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end,rssi_dbm,snr_db
//! monitoring,w,,b,c,,,2026-01-01T00:00:00Z,2026-01-01T00:05:00Z,,
//! transmission,t,a,b,c,p,1,2026-01-01T00:01:00Z,,,
//! reception,r,a,b,c,p,1,2026-01-01T00:01:01Z,,-90,-2
//! ```
//!
//! - Required columns are `event`, `event_id` and `receiver`. Other columns
//!   are optional unless required by a particular event.
//! - A `reception` records hearing a frame, with optional RSSI in dBm and
//!   SNR in dB. A `transmission` records one explicit radio attempt with
//!   intended receiver. `sender` is the emitting radio, `original_sender`
//!   the application source. Set `relayed` to true for relays. A relayed
//!   reception with unknown emitter needs an original sender and cannot
//!   establish per-link error.
//! - `packet_id`, `attempt_id` and `channel` are independent identifiers.
//!   Missing attempt or timing data do not imply loss. `monitoring` explicitly
//!   certifies continuous listening AND logging by the receiver on its
//!   channel from `time` inclusive to `end` exclusive. Both times require
//!   RFC 3339 dates with Z or known numeric offsets.
//! - Optional WGS84 `lat_deg` and `lon_deg` locate the reporting radio
//!   (sender on transmission, receiver otherwise). `metadata` is free text.
//!   Recording-wide conditions go in [SourceMetadata]. This format is
//!   independent of any firmware-specific receive log.
//! - Reception-only measurements may include `frequency_mhz`, `bandwidth_hz`,
//!   `noise_dbm`, and `snr_reference`. Only `receiver_floor` certifies SNR
//!   relative to total receiver input noise at the stated bandwidth.

mod csv;
pub mod matching;
pub mod score;
pub mod validation;
mod waev;

use super::jobs::CancellationToken;
use chrono::{DateTime, FixedOffset};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ROWS: usize = 50_000;
const CHUNK: usize = 16 * 1024;
const FIELD_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFormat {
    CsvV1,
    WaevV1,
}

/// Supplied by the recording owner. Leave undocumented values absent.
/// Reliable listening intervals belong in explicit monitoring events.
#[derive(Clone, Default, Debug)]
pub struct SourceMetadata {
    pub rights: Option<String>,
    pub timezone: Option<String>,
    pub sampling: Option<String>,
    pub clock_error_ms: Option<f64>,
    pub position_accuracy_m: Option<f64>,
    pub antenna_height_reference: Option<String>,
    pub hardware: Option<String>,
    pub firmware_revision: Option<String>,
    pub radio_settings: Option<String>,
}

pub struct ImportRequest<'a> {
    pub format: SourceFormat,
    pub bytes: &'a [u8],
    pub metadata: SourceMetadata,
}

impl<'a> ImportRequest<'a> {
    pub fn csv(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            format: SourceFormat::CsvV1,
            metadata: SourceMetadata::default(),
        }
    }
}

#[derive(Debug)]
pub struct SourceManifest {
    pub sha256: [u8; 32],
    pub format: SourceFormat,
    pub metadata: SourceMetadata,
    pub coordinate_units: &'static str,
}

#[derive(Debug)]
pub struct ImportPreview {
    pub mapping: Vec<ColumnMapping>,
    pub set: ObservationSet,
}

#[derive(Clone, Copy, Debug)]
pub struct ColumnMapping {
    pub column: &'static str,
    pub unit: &'static str,
}

#[derive(Debug)]
pub struct ObservationSet {
    pub manifest: SourceManifest,
    pub receptions: Vec<Reception>,
    pub transmissions: Vec<Transmission>,
    pub monitoring_windows: Vec<MonitoringWindow>,
    pub undirected_pairs: Vec<UndirectedPair>,
    /// Waev catalog locations, not time-stamped receiver locations.
    pub station_positions: BTreeMap<String, (f64, f64)>,
}

#[derive(Debug)]
pub struct Origin {
    /// CSV record or one-based link number across Waev nodes in source order.
    pub row: usize,
    /// Non-empty input fields. For Waev, tx_* means id to p, rx_* means p to id.
    pub fields: Vec<&'static str>,
}

#[derive(Default, Debug)]
pub struct Event {
    pub origins: Vec<Origin>,
    /// Waev aggregates use the direction and channel in lieu of event IDs.
    pub event_id: Option<String>,
    pub channel: Option<String>,
    pub at: Option<DateTime<FixedOffset>>,
    pub packet_id: Option<String>,
    pub attempt_id: Option<String>,
    pub original_sender: Option<String>,
    pub relayed: Option<bool>,
    pub position: Option<(f64, f64)>,
    pub metadata: Option<String>,
}

#[derive(Debug)]
pub struct Reception {
    pub event: Event,
    pub sender: Option<String>,
    pub receiver: String,
    pub rssi_dbm: Option<f64>,
    pub snr_db: Option<f64>,
    pub measurement: Measurement,
    pub conflicted: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Measurement {
    pub frequency_mhz: Option<f64>,
    pub bandwidth_hz: Option<f64>,
    pub noise_dbm: Option<f64>,
    /// Waev station aggregate, never a same-channel event measurement.
    pub station_noise_dbm: Option<f64>,
    pub receiver_floor_reference: bool,
}

impl Reception {
    /// Directional evidence only. Radio and model compatibility still need review.
    pub fn usable_for_link_error(&self) -> bool {
        self.sender.is_some() && self.rssi_dbm.is_some() && !self.conflicted
    }
}

#[derive(Debug)]
pub struct Transmission {
    pub event: Event,
    pub sender: String,
    pub receiver: String,
}

#[derive(Debug)]
pub struct MonitoringWindow {
    pub event: Event,
    pub receiver: String,
    pub start: DateTime<FixedOffset>,
    pub end: DateTime<FixedOffset>,
}

#[derive(Debug)]
pub struct UndirectedPair {
    pub event: Event,
    pub stations: [String; 2],
}

#[derive(Debug)]
pub enum ImportError {
    Canceled,
    TooLarge,
    Row { row: usize, reason: &'static str },
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canceled => write!(f, "Observation import canceled"),
            Self::TooLarge => write!(f, "Recording exceeds the {MAX_BYTES} byte limit"),
            Self::Row { row, reason } => write!(f, "Row {row}: {reason}"),
        }
    }
}
impl std::error::Error for ImportError {}

fn check(cancel: &CancellationToken) -> Result<(), ImportError> {
    cancel.check().map_err(|_| ImportError::Canceled)
}

fn timestamp(text: &str, row: usize) -> Result<DateTime<FixedOffset>, ImportError> {
    let invalid = || ImportError::Row {
        row,
        reason: "Expected an RFC 3339 timestamp with known offset and at most nanosecond precision",
    };
    let time = DateTime::parse_from_rfc3339(text).map_err(|_| invalid())?;
    if text.ends_with("-00:00")
        || time.timestamp_subsec_nanos() >= 1_000_000_000
        || text
            .split_once('.')
            .is_some_and(|(_, part)| part.bytes().take_while(u8::is_ascii_digit).count() > 9)
    {
        return Err(invalid());
    }
    Ok(time)
}

pub fn import_observations(
    request: &ImportRequest,
    cancel: &CancellationToken,
) -> Result<ImportPreview, ImportError> {
    check(cancel)?;
    if request.bytes.len() > MAX_BYTES {
        return Err(ImportError::TooLarge);
    }
    let m = &request.metadata;
    if [
        &m.rights,
        &m.timezone,
        &m.sampling,
        &m.antenna_height_reference,
        &m.hardware,
        &m.firmware_revision,
        &m.radio_settings,
    ]
    .into_iter()
    .flatten()
    .any(|s| s.len() > FIELD_BYTES)
        || [m.clock_error_ms, m.position_accuracy_m]
            .into_iter()
            .flatten()
            .any(|v| !v.is_finite() || v < 0.0)
    {
        return Err(ImportError::Row {
            row: 1,
            reason: "Recording metadata exceeds field limits or has invalid uncertainty",
        });
    }
    let mut hash = Sha256::new();
    for chunk in request.bytes.chunks(CHUNK) {
        check(cancel)?;
        hash.update(chunk);
    }
    let mut set = ObservationSet {
        manifest: SourceManifest {
            sha256: hash.finalize().into(),
            format: request.format,
            metadata: m.clone(),
            coordinate_units: "WGS84 decimal degrees",
        },
        receptions: Vec::new(),
        transmissions: Vec::new(),
        monitoring_windows: Vec::new(),
        undirected_pairs: Vec::new(),
        station_positions: BTreeMap::new(),
    };
    let mapping = match request.format {
        SourceFormat::CsvV1 => csv::parse(request.bytes, cancel, &mut set)?,
        SourceFormat::WaevV1 => waev::parse(request.bytes, cancel, &mut set)?,
    };
    check(cancel)?;
    Ok(ImportPreview { mapping, set })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csv_preview(text: &str) -> Result<ImportPreview, ImportError> {
        import_observations(
            &ImportRequest::csv(text.as_bytes()),
            &CancellationToken::new(),
        )
    }

    #[test]
    fn observation_directionality() {
        let header = "event,event_id,sender,receiver,channel,rssi_dbm\n";
        let heard = csv_preview(&format!("{header}reception,h,a,b,c,\n"))
            .unwrap()
            .set;
        assert_eq!(heard.receptions.len(), 1);
        assert_eq!(heard.receptions[0].rssi_dbm, None);
        let single = "reception,one,a,b,c,-85\n";
        let set = csv_preview(&format!("{header}{single}{single}"))
            .unwrap()
            .set;
        let rssi_directions = set
            .receptions
            .iter()
            .filter(|r| r.rssi_dbm.is_some())
            .count();
        let inferred_attempts = set.transmissions.len();
        assert_eq!((rssi_directions, inferred_attempts), (1, 0));
        assert_eq!(set.receptions.len(), 1);
        let forward = &set.receptions[0];
        assert_eq!(forward.sender.as_deref(), Some("a"));
        assert_eq!(forward.receiver, "b");
        assert_eq!(forward.rssi_dbm, Some(-85.0));
        let reverse = "reception,two,b,a,c,-95\n";
        let both = csv_preview(&format!("{header}{single}{reverse}{reverse}"))
            .unwrap()
            .set;
        assert_eq!(both.receptions.len(), 2);
        assert_eq!(both.receptions[1].sender.as_deref(), Some("b"));
        assert_eq!(both.receptions[1].rssi_dbm, Some(-95.0));
    }

    #[test]
    fn csv_import_reports_bad_rows_and_rejects_conflicting_duplicates() {
        for (input, row) in [
            ("event_id,sender\n1,a", 1),
            ("event,event_id,receiver,rssi_mw", 1),
            ("event,event_id,receiver,receiver", 1),
            ("event,event_id,sender,receiver\nreception,u,a,\"b", 2),
            (
                "event,event_id,sender,receiver,rssi_dbm\nreception,u,a,b,NaN",
                2,
            ),
            (
                "event,event_id,sender,receiver,snr_db\nreception,u,a,b,-3dB",
                2,
            ),
            (
                "event,event_id,sender,receiver,snr_reference\nreception,u,a,b,margin",
                2,
            ),
            (
                "event,event_id,sender,receiver,frequency_mhz\nreception,u,a,b,0",
                2,
            ),
            (
                "event,event_id,sender,receiver,bandwidth_hz\nreception,u,a,b,-1",
                2,
            ),
            (
                "event,event_id,sender,receiver,lat_deg,lon_deg\nreception,u,a,b,91,12",
                2,
            ),
            (
                "event,event_id,sender,receiver,time\nreception,u,a,b,2026-12-12T00:00:00",
                2,
            ),
            (
                "event,event_id,sender,receiver,time\nreception,u,a,b,2026-12-12T00:00:00-00:00",
                2,
            ),
            (
                "event,event_id,sender,receiver\nreception,u,a,b\nreception,u,a,c",
                3,
            ),
            (
                "event,event_id,sender,receiver,rssi_dbm\ntransmission,u,a,b,-110",
                2,
            ),
        ] {
            assert!(
                matches!(csv_preview(input), Err(ImportError::Row { row: actual, .. }) if actual == row),
                "{input}"
            );
        }
    }

    #[test]
    fn csv_import_rollover_and_unknown_last_hop() {
        let preview = csv_preview(concat!(
            "event,event_id,sender,receiver,original_sender,relayed,packet_id,attempt_id,time,end,channel,rssi_dbm,lat_deg,lon_deg,metadata\n",
            "monitoring,w,,b,,,,,2026-01-01T23:59:59-01:00,2026-01-02T01:01:00Z,c,,,,\n",
            "transmission,t,a,b,o,true,p,x,2026-01-02T01:00:00Z,,c,,,,\n",
            "reception,r,,b,o,true,p,x,2026-01-02T01:00:01Z,,c,-75,1,-2,\"x,y\""
        )).unwrap();
        assert!(
            preview
                .mapping
                .iter()
                .any(|m| m.column == "rssi_dbm" && m.unit == "dBm")
        );
        let window = &preview.set.monitoring_windows[0];
        assert_eq!((window.end - window.start).num_seconds(), 61);
        let tx = &preview.set.transmissions[0];
        assert_eq!(tx.sender, "a");
        assert_eq!(tx.event.original_sender.as_deref(), Some("o"));
        assert_eq!(
            tx.event.at.unwrap().timestamp(),
            window.start.timestamp() + 1
        );
        let rx = &preview.set.receptions[0];
        assert!(rx.sender.is_none());
        assert!(!rx.usable_for_link_error());
        assert_eq!(rx.event.position, Some((1.0, -2.0)));
        assert_eq!(rx.event.metadata.as_deref(), Some("x,y"));
        assert_eq!(rx.event.origins[0].row, 4);
        assert!(rx.event.origins[0].fields.contains(&"rssi_dbm"));
    }

    #[test]
    fn csv_import_boundaries_and_cancellation() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            import_observations(&ImportRequest::csv(b""), &cancel),
            Err(ImportError::Canceled)
        ));
        let header = "event,event_id,sender,receiver\n";
        assert!(csv_preview(&format!("{header}reception,u,a,{}", "b".repeat(257))).is_err());
        assert!(
            csv_preview(&format!(
                "{header}{}",
                "reception,u,a,b\n".repeat(MAX_ROWS + 1)
            ))
            .is_err()
        );
        assert!(matches!(
            csv_preview(&"a".repeat(MAX_BYTES + 1)),
            Err(ImportError::TooLarge)
        ));
    }

    fn waev_fixture() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/waev-directional.json"
        ))
        .unwrap()
    }

    fn waev_preview(value: serde_json::Value) -> Result<ImportPreview, ImportError> {
        let bytes = serde_json::to_vec(&value).unwrap();
        import_observations(
            &ImportRequest {
                format: SourceFormat::WaevV1,
                ..ImportRequest::csv(&bytes)
            },
            &CancellationToken::new(),
        )
    }

    #[test]
    fn waev_reciprocals_unknown_pairs_and_conflicts() {
        let mut value = waev_fixture();
        let both = waev_preview(value.clone()).unwrap().set;
        assert_eq!(both.receptions.len(), 2);
        assert_eq!(both.receptions[0].rssi_dbm, Some(-91.0));
        assert_eq!(both.receptions[0].event.origins.len(), 2);
        assert!(
            both.receptions[0].event.origins[1]
                .fields
                .contains(&"rx_rssi")
        );
        assert_eq!(both.receptions[1].rssi_dbm, Some(-82.0));
        assert_eq!(
            both.receptions[1].measurement.station_noise_dbm,
            Some(-102.)
        );
        assert_eq!(both.receptions[1].measurement.noise_dbm, None);
        assert_eq!(both.receptions[1].measurement.frequency_mhz, Some(910.525));
        value["nodes"][1]["links"][0]["rx_rssi"] = (-97).into();
        let conflict = waev_preview(value.clone()).unwrap().set;
        assert_eq!(conflict.receptions.len(), 2);
        let unresolved = conflict.receptions.iter().find(|rx| rx.conflicted).unwrap();
        assert_eq!(unresolved.sender.as_deref(), Some("000000000000000A"));
        assert!(!unresolved.usable_for_link_error());
        assert_eq!(unresolved.rssi_dbm, None);
        value["nodes"][1]["links"] = serde_json::json!([]);
        value["nodes"][0]["links"] = serde_json::json!([
            {"p":"000000000000000B","ch":"910525000:62500:7","rssi":-90,"pk_d":[1.5]},
            {"p":"000000000000000B","ch":"910525001:62500:7","rx_rssi":-88,"pk_d":[2]},
            {"p":"000000000000000B","ch":"910525002:62500:7","rx_snr":-1}
        ]);
        let set = waev_preview(value).unwrap().set;
        assert_eq!(set.undirected_pairs.len(), 1);
        assert_eq!(set.receptions.len(), 2);
        assert_eq!(
            set.receptions[0].sender.as_deref(),
            Some("000000000000000B")
        );
        assert_eq!(set.receptions[0].receiver, "000000000000000A");
        assert_eq!(set.receptions[1].rssi_dbm, None);
        assert_eq!(set.receptions[1].snr_db, Some(-1.0));
        let rssi_directions = set
            .receptions
            .iter()
            .filter(|r| r.rssi_dbm.is_some())
            .count();
        let inferred_attempts = set.transmissions.len();
        assert_eq!((rssi_directions, inferred_attempts), (1, 0));
    }

    #[test]
    fn rejected_waev_rows_explain_units_and_positions() {
        let mut value = waev_fixture();
        value["nodes"][0]["links"][0]["ch"] = "915MHz".into();
        assert!(matches!(
            waev_preview(value),
            Err(ImportError::Row { row: 1, .. })
        ));
        let mut value = waev_fixture();
        value["nodes"][1]["lat"] = 91.into();
        assert!(matches!(
            waev_preview(value),
            Err(ImportError::Row { row: 2, .. })
        ));
        let mut value = waev_fixture();
        value["generated_at"] = "2026-12-12".into();
        assert!(waev_preview(value).is_err());
    }

    #[test]
    fn waev_missing_catalog_peer_is_visible_in_preview() {
        let mut value = waev_fixture();
        value["nodes"][0]["links"][0]["p"] = "000000000000000C".into();
        let set = waev_preview(value).unwrap().set;
        assert!(
            set.receptions
                .iter()
                .any(|rx| rx.receiver == "000000000000000C")
        );
        assert!(!set.station_positions.contains_key("000000000000000C"));
    }

    #[test]
    fn waev_channel_identity_compares_all_three_numeric_components() {
        let mut value = waev_fixture();
        value["nodes"][1]["links"][0]["ch"] = "910525000:62500:07".into();
        value["nodes"][1]["links"][0]["rx_rssi"] = (-97).into();
        let set = waev_preview(value.clone()).unwrap().set;
        assert_eq!(set.receptions.len(), 2);
        for rx in &set.receptions {
            assert_eq!(rx.event.channel.as_deref(), Some("910525000:62500:7"));
            assert_eq!(rx.event.origins.len(), 2);
            if rx.receiver == "000000000000000B" {
                assert!(rx.conflicted);
                assert_eq!(rx.rssi_dbm, None);
            } else {
                assert_eq!(rx.rssi_dbm, Some(-82.0));
            }
        }
        for distinct in [
            "910525001:62500:7",
            "910525000:125000:7",
            "910525000:62500:8",
        ] {
            value["nodes"][1]["links"][0]["ch"] = distinct.into();
            let set = waev_preview(value.clone()).unwrap().set;
            assert_eq!(set.receptions.len(), 4);
            assert!(set.receptions.iter().all(Reception::usable_for_link_error));
        }
    }

    #[test]
    fn waev_duplicate_normalized_station_reports_offending_row() {
        let mut value = waev_fixture();
        value["nodes"][1]["id"] = " 000000000000000a ".into();
        value["nodes"][1]["links"] = serde_json::json!([]);
        let error = waev_preview(value).unwrap_err();
        assert!(matches!(error, ImportError::Row{row:2,reason} if reason.contains("Duplicate")));
    }
}
