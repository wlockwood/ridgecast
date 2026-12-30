//! Adapter for the beta Waev dataset. Catalog links are aggregate evidence.
//! No axis date, export time or decayed packet count identifies a send.

use super::*;
use crate::analysis::waev::Dataset;
use std::io::{BufReader, Read};

const MAPPING: &[(&str, &str)] = &[
    ("id", "station ID"),
    ("p", "peer ID"),
    ("ch", "Hz:Hz:SF"),
    ("lat", "degrees"),
    ("lon", "degrees"),
    ("tx_rssi", "dBm"),
    ("rx_rssi", "dBm"),
    ("tx_snr", "dB"),
    ("rx_snr", "dB"),
];

/// Bound JSON string lengths, object count and array growth before Serde
/// allocates owned station and link records. Serde still validates the syntax.
fn preflight(bytes: &[u8], cancel: &CancellationToken) -> Result<(), ImportError> {
    let mut objects = 0;
    let mut separators = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut length = 0;
    let mut line = 1;
    for chunk in bytes.chunks(CHUNK) {
        check(cancel)?;
        for &b in chunk {
            if b == b'\n' {
                line += 1;
            }
            if quoted {
                if !escaped && b == b'"' {
                    quoted = false;
                    continue;
                }
                escaped = !escaped && b == b'\\';
                length += 1;
                if length > 1024 {
                    return Err(ImportError::Row {
                        row: line,
                        reason: "Waev string exceeds 1024 encoded bytes",
                    });
                }
            } else {
                match b {
                    b'"' => {
                        quoted = true;
                        length = 0;
                    }
                    b'{' => objects += 1,
                    b',' => separators += 1,
                    _ => {}
                }
                if objects > MAX_ROWS + 2 || separators > MAX_ROWS * 16 {
                    return Err(ImportError::Row {
                        row: line,
                        reason: "Too many Waev records or array entries",
                    });
                }
            }
        }
    }
    Ok(())
}

pub(super) struct Recording<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) cancel: &'a CancellationToken,
}

impl Read for Recording<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        check(self.cancel).map_err(std::io::Error::other)?;
        self.bytes.read(buffer)
    }
}

pub(super) fn parse(
    bytes: &[u8],
    cancel: &CancellationToken,
    set: &mut ObservationSet,
) -> Result<Vec<ColumnMapping>, ImportError> {
    preflight(bytes, cancel)?;
    let reader = Recording { bytes, cancel };
    let parsed = Dataset::parse_recording(BufReader::with_capacity(CHUNK, reader), cancel.flag());
    check(cancel)?;
    let dataset = parsed.map_err(|(row, reason)| ImportError::Row { row, reason })?;
    timestamp(&dataset.generated_at, 1)?;
    for station in dataset.map_stations() {
        check(cancel)?;
        set.station_positions
            .insert(station.id.clone(), (station.lat, station.lon));
    }
    for observation in dataset.observations() {
        check(cancel)?;
        let mut event = Event {
            channel: Some(observation.channel.to_owned()),
            ..Event::default()
        };
        for link in observation.origins {
            check(cancel)?;
            let mut fields = vec!["id", "p", "ch"];
            fields.extend(link.rssi_field);
            fields.extend(link.snr_field);
            event.origins.push(Origin {
                row: link.row,
                fields,
            });
        }
        let [first, second] = observation.stations.map(str::to_owned);
        if observation.directed {
            let channel = crate::analysis::waev::channel_components(observation.channel);
            let station_noise_dbm = dataset.station_noise_dbm(&second);
            set.receptions.push(Reception {
                event,
                sender: Some(first),
                receiver: second,
                rssi_dbm: observation.rssi_dbm,
                snr_db: observation.snr_db,
                measurement: Measurement {
                    frequency_mhz: channel.map(|(hz, _, _)| hz as f64 / 1e6),
                    bandwidth_hz: channel.map(|(_, hz, _)| f64::from(hz)),
                    station_noise_dbm,
                    ..Default::default()
                },
                conflicted: observation.conflicted,
            });
        } else {
            set.undirected_pairs.push(UndirectedPair {
                event,
                stations: [first, second],
            });
        }
    }
    Ok(MAPPING
        .iter()
        .map(|&(column, unit)| ColumnMapping { column, unit })
        .collect())
}
