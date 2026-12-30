//! Fixed-capacity field decoding for the CSV mapping documented on the parent module.

use super::*;
use csv_core::{ReadFieldResult, Reader};
use std::collections::HashMap;

const COLUMNS: &[(&str, &str)] = &[
    ("event", "kind"),
    ("event_id", "ID"),
    ("sender", "ID"),
    ("receiver", "ID"),
    ("original_sender", "ID"),
    ("relayed", "boolean"),
    ("packet_id", "ID"),
    ("attempt_id", "ID"),
    ("time", "RFC 3339"),
    ("end", "RFC 3339"),
    ("channel", "ID"),
    ("lat_deg", "degrees"),
    ("lon_deg", "degrees"),
    ("rssi_dbm", "dBm"),
    ("snr_db", "dB"),
    ("noise_dbm", "dBm"),
    ("frequency_mhz", "MHz"),
    ("bandwidth_hz", "Hz"),
    ("snr_reference", "reference"),
    ("metadata", "text"),
];

fn header(fields: &[String]) -> Result<Vec<ColumnMapping>, ImportError> {
    let mut mapping = Vec::new();
    for name in fields {
        let Some(&(column, unit)) = COLUMNS.iter().find(|(field, _)| *field == name) else {
            return Err(ImportError::Row {
                row: 1,
                reason: "Unrecognized CSV v1 column or units",
            });
        };
        if mapping.iter().any(|m: &ColumnMapping| m.column == column) {
            return Err(ImportError::Row {
                row: 1,
                reason: "Duplicate column",
            });
        }
        mapping.push(ColumnMapping { column, unit });
    }
    if ["event", "event_id", "receiver"]
        .iter()
        .any(|key| !fields.iter().any(|f| f == key))
    {
        return Err(ImportError::Row {
            row: 1,
            reason: "CSV v1 requires event, event_id and receiver",
        });
    }
    Ok(mapping)
}

enum Stored {
    Rx(usize),
    Tx(usize),
    Window(usize),
}

impl Stored {
    fn event<'a>(&self, set: &'a mut ObservationSet) -> &'a mut Event {
        match *self {
            Self::Rx(i) => &mut set.receptions[i].event,
            Self::Tx(i) => &mut set.transmissions[i].event,
            Self::Window(i) => &mut set.monitoring_windows[i].event,
        }
    }
}

#[derive(Default)]
struct Parser {
    mapping: Vec<ColumnMapping>,
    // A fresh index per source. Never infer identity from a packet sequence number.
    seen: HashMap<String, (Vec<String>, Stored)>,
}

impl Parser {
    fn record(
        &mut self,
        row: usize,
        fields: Vec<String>,
        set: &mut ObservationSet,
    ) -> Result<(), ImportError> {
        let err = |reason| ImportError::Row { row, reason };
        if row == 1 {
            self.mapping = header(&fields)?;
            return Ok(());
        }
        if row > MAX_ROWS + 1 {
            return Err(err("Too many CSV rows"));
        }
        if fields.len() != self.mapping.len() {
            return Err(err("Field count differs from header"));
        }
        let mut values = BTreeMap::new();
        for (field, m) in fields.iter().zip(&self.mapping) {
            if !field.is_empty() {
                values.insert(m.column, field.as_str());
            }
        }
        let get = |name| values.get(name).copied();
        let id = get("event_id")
            .ok_or_else(|| err("Missing event ID"))?
            .to_owned();
        let origin = Origin {
            row,
            fields: values.keys().copied().collect(),
        };
        if let Some((prior, index)) = self.seen.get(&id) {
            if fields != *prior {
                return Err(err("Conflicting values for an earlier event ID"));
            }
            index.event(set).origins.push(origin);
            return Ok(());
        }
        let number = |key, reason| {
            get(key)
                .map(|v| {
                    v.parse::<f64>()
                        .ok()
                        .filter(|x| x.is_finite())
                        .ok_or_else(|| err(reason))
                })
                .transpose()
        };
        let position = match (
            number("lat_deg", "Expected finite latitude in degrees")?,
            number("lon_deg", "Expected finite longitude in degrees")?,
        ) {
            (Some(lat), Some(lon))
                if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
            {
                Some((lat, lon))
            }
            (None, None) => None,
            _ => return Err(err("Expected both WGS84 coordinates in range")),
        };
        let sender = get("sender").map(str::to_owned);
        let receiver = get("receiver")
            .ok_or_else(|| err("Missing receiver"))?
            .to_owned();
        if sender.as_ref() == Some(&receiver) {
            return Err(err("Emitter and receiver must differ"));
        }
        let event = Event {
            origins: vec![origin],
            event_id: Some(id.clone()),
            channel: get("channel").map(str::to_owned),
            at: get("time").map(|v| timestamp(v, row)).transpose()?,
            packet_id: get("packet_id").map(str::to_owned),
            attempt_id: get("attempt_id").map(str::to_owned),
            original_sender: get("original_sender").map(str::to_owned),
            relayed: get("relayed")
                .map(|v| {
                    v.parse()
                        .map_err(|_| err("Expected true or false for relayed"))
                })
                .transpose()?,
            position,
            metadata: get("metadata").map(str::to_owned),
        };
        let kind = get("event");
        if kind != Some("reception")
            && [
                "rssi_dbm",
                "snr_db",
                "noise_dbm",
                "frequency_mhz",
                "bandwidth_hz",
                "snr_reference",
            ]
            .iter()
            .any(|key| get(key).is_some())
        {
            return Err(err("Radio measurements require a reception"));
        }
        if kind != Some("monitoring") && get("end").is_some() {
            return Err(err("End time requires a monitoring window"));
        }
        let index = match kind {
            Some("reception") => {
                if sender.is_none()
                    && !(event.relayed == Some(true) && event.original_sender.is_some())
                {
                    return Err(err("Missing emitter or relay information"));
                }
                let rssi_dbm = number("rssi_dbm", "Expected finite RSSI in dBm")?;
                let snr_db = number("snr_db", "Expected finite SNR in dB")?;
                let measurement = Measurement {
                    frequency_mhz: number("frequency_mhz", "Expected finite MHz")?,
                    bandwidth_hz: number("bandwidth_hz", "Expected finite Hz")?,
                    noise_dbm: number("noise_dbm", "Expected finite receiver noise in dBm")?,
                    station_noise_dbm: None,
                    receiver_floor_reference: match get("snr_reference") {
                        Some("receiver_floor") => true,
                        None => false,
                        _ => return Err(err("Use receiver_floor or leave snr_reference blank")),
                    },
                };
                if measurement.frequency_mhz.is_some_and(|v| v <= 0.)
                    || measurement.bandwidth_hz.is_some_and(|v| v <= 0.)
                {
                    return Err(err("Expected positive measurement frequency and bandwidth"));
                }
                set.receptions.push(Reception {
                    event,
                    sender,
                    receiver,
                    rssi_dbm,
                    snr_db,
                    measurement,
                    conflicted: false,
                });
                Stored::Rx(set.receptions.len() - 1)
            }
            Some("transmission") => {
                let sender = sender.ok_or_else(|| err("A transmission requires its emitter"))?;
                set.transmissions.push(Transmission {
                    event,
                    sender,
                    receiver,
                });
                Stored::Tx(set.transmissions.len() - 1)
            }
            Some("monitoring") => {
                if sender.is_some()
                    || event.original_sender.is_some()
                    || event.relayed.is_some()
                    || event.packet_id.is_some()
                    || event.attempt_id.is_some()
                {
                    return Err(err("Monitoring is independent of packets and senders"));
                }
                let (Some(start), Some(end), Some(_)) = (event.at, get("end"), &event.channel)
                else {
                    return Err(err("Monitoring requires time, end and channel"));
                };
                let end = timestamp(end, row)?;
                if start >= end {
                    return Err(err("Monitoring must end after it starts"));
                }
                set.monitoring_windows.push(MonitoringWindow {
                    event,
                    receiver,
                    start,
                    end,
                });
                Stored::Window(set.monitoring_windows.len() - 1)
            }
            _ => return Err(err("Unknown event type")),
        };
        self.seen.insert(id, (fields, index));
        Ok(())
    }
}

pub(super) fn parse(
    bytes: &[u8],
    cancel: &CancellationToken,
    set: &mut ObservationSet,
) -> Result<Vec<ColumnMapping>, ImportError> {
    let mut reader = Reader::new();
    let mut parser = Parser::default();
    let mut fields = Vec::new();
    let mut row = 1;
    let mut input = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let mut start = input;
    let mut output = [0; FIELD_BYTES + 1];
    let mut used = 0;
    loop {
        check(cancel)?;
        let (state, read, written) =
            reader.read_field(&input[..input.len().min(CHUNK)], &mut output[used..]);
        input = &input[read..];
        used += written;
        let err = |reason| ImportError::Row { row, reason };
        if used > FIELD_BYTES {
            return Err(err("CSV field exceeds 256 bytes"));
        }
        match state {
            ReadFieldResult::InputEmpty => continue,
            ReadFieldResult::OutputFull => return Err(err("CSV field exceeds 256 bytes")),
            ReadFieldResult::End => break,
            ReadFieldResult::Field { record_end } => {
                // csv-core intentionally accepts broken quotes, even at EOF.
                // Require exactly two wrapping quotes and doubled inner quotes.
                let encoded = &start[..start.len() - input.len()];
                start = input;
                let encoded = encoded.trim_ascii_start();
                let encoded = encoded
                    .strip_suffix(b",")
                    .unwrap_or(encoded)
                    .trim_ascii_end();
                if encoded.contains(&b'"')
                    && (!encoded.starts_with(b"\"")
                        || !encoded.ends_with(b"\"")
                        || encoded.len()
                            != used + 2 + output[..used].iter().filter(|&&b| b == b'"').count())
                {
                    return Err(err("Malformed CSV quoting"));
                }
                if fields.len() == COLUMNS.len() {
                    return Err(err("Too many CSV columns"));
                }
                let value =
                    std::str::from_utf8(&output[..used]).map_err(|_| err("Expected UTF-8"))?;
                if value.trim() != value || value.chars().any(char::is_control) {
                    return Err(err(
                        "Unexpected surrounding whitespace or control character",
                    ));
                }
                fields.push(value.to_owned());
                used = 0;
                if record_end {
                    parser.record(row, std::mem::take(&mut fields), set)?;
                    row += 1;
                }
            }
        }
    }
    if row < 3 {
        return Err(ImportError::Row {
            row,
            reason: "Expected a header and at least one observation",
        });
    }
    Ok(parser.mapping)
}
