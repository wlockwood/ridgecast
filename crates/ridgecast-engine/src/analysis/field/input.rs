//! Bounded, private CSV and GPX input. Column choice precedes any RF work.
use super::check;
use std::{collections::HashMap, io::Read, path::Path, sync::atomic::AtomicBool};

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 400_000;
pub const MAX_ROWS: usize = 25_000;
const MAX_COLUMNS: usize = 64;
const CELL_BYTES: usize = 512;

#[derive(Default)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mapping {
    pub latitude: Option<usize>,
    pub longitude: Option<usize>,
    pub rssi: Option<usize>,
    pub snr: Option<usize>,
    pub source: Option<usize>,
    pub timestamp: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Observation {
    pub lat: f64,
    pub lon: f64,
    pub rssi_dbm: Option<f64>,
    pub snr_db: Option<f64>,
    pub source: Option<u32>,
    pub timestamp: Option<String>,
}

impl Mapping {
    pub fn guess(table: &Table) -> Self {
        let find = |names: &[&str]| {
            table
                .headers
                .iter()
                .position(|h| names.iter().any(|s| h.trim().eq_ignore_ascii_case(s)))
        };
        Self {
            latitude: find(&["lat", "latitude"]),
            longitude: find(&["lon", "longitude", "lng"]),
            rssi: find(&["rssi", "rssi_dbm", "rssi (dbm)", "rx_power_dbm"]),
            snr: find(&["snr", "snr_db", "snr (db)"]),
            source: find(&["source_node_id", "source", "tx_id", "node_id"]),
            timestamp: find(&["timestamp", "time", "datetime"]),
        }
    }

    pub fn validate(self, width: usize) -> Result<(), String> {
        if self.latitude.is_none()
            || self.longitude.is_none()
            || (self.rssi.is_none() && self.snr.is_none())
        {
            return Err("Map latitude, longitude and at least one of RSSI or SNR.".into());
        }
        let mut assigned = [false; MAX_COLUMNS];
        for index in [
            self.latitude,
            self.longitude,
            self.rssi,
            self.snr,
            self.source,
            self.timestamp,
        ]
        .into_iter()
        .flatten()
        {
            if index >= width
                || index >= MAX_COLUMNS
                || std::mem::replace(&mut assigned[index], true)
            {
                return Err("Choose a different column for each measurement field.".into());
            }
        }
        Ok(())
    }

    fn parse(self, row: &[String]) -> Result<Observation, String> {
        let value = |index: Option<usize>| {
            index
                .and_then(|i| row.get(i))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        };
        let number = |index, min, max, name| {
            value(index)
                .map(|s| {
                    s.parse::<f64>()
                        .ok()
                        .filter(|v| (min..=max).contains(v))
                        .ok_or_else(|| format!("Invalid {name} ({min} to {max})."))
                })
                .transpose()
        };
        let lat = number(self.latitude, -90., 90., "latitude")?.ok_or("Missing latitude.")?;
        let lon = number(self.longitude, -180., 180., "longitude")?.ok_or("Missing longitude.")?;
        let rssi_dbm = number(self.rssi, -300., 100., "RSSI in dBm")?;
        let snr_db = number(self.snr, -200., 200., "SNR in dB")?;
        if rssi_dbm.is_none() && snr_db.is_none() {
            return Err("Missing RSSI and SNR.".into());
        }
        Ok(Observation {
            lat,
            lon,
            rssi_dbm,
            snr_db,
            source: value(self.source)
                .map(|s| s.parse::<u32>().map_err(|_| "Invalid source node ID."))
                .transpose()?,
            timestamp: value(self.timestamp).map(str::to_owned),
        })
    }
}

impl Table {
    pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Self, String> {
        check(cancel)?;
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        let mut chunk = [0; 32768];
        loop {
            check(cancel)?;
            let n = file.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            if bytes.len() + n > MAX_BYTES {
                return Err("Field log exceeds 8 MiB.".into());
            }
            bytes.extend_from_slice(&chunk[..n]);
        }
        let s = std::str::from_utf8(&bytes)
            .map_err(|_| "Expected UTF-8 field data.")?
            .trim_start_matches('\u{feff}');
        match path
            .extension()
            .and_then(|p| p.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "gpx" => Self::gpx(s, cancel),
            "csv" => Self::csv(s, cancel),
            _ => Err("Choose a CSV or GPX file.".into()),
        }
    }

    pub fn observations(
        &self,
        mapping: Mapping,
        cancel: &AtomicBool,
    ) -> Result<Vec<Observation>, String> {
        check(cancel)?;
        mapping.validate(self.headers.len())?;
        if self.rows.is_empty() || self.rows.len() > MAX_ROWS {
            return Err("Expected 1 to 25,000 observations.".into());
        }
        self.rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                check(cancel)?;
                mapping
                    .parse(row)
                    .map_err(|e| format!("Observation {}. {e}", i + 1))
            })
            .collect()
    }

    fn push(&mut self, row: Vec<String>) -> Result<(), String> {
        if self.rows.len() >= MAX_ROWS || (self.rows.len() + 1) * self.headers.len() > MAX_FIELDS {
            return Err("Field import exceeds 25,000 records or 400,000 cells.".into());
        }
        if row.iter().any(|v| v.len() > CELL_BYTES) {
            return Err("Field value exceeds 512 bytes.".into());
        }
        self.rows.push(row);
        Ok(())
    }

    fn finish(self) -> Result<Self, String> {
        if self.rows.is_empty() {
            return Err("No measurement points found.".into());
        }
        Ok(self)
    }

    fn csv(s: &str, cancel: &AtomicBool) -> Result<Self, String> {
        let mut reader = csv::ReaderBuilder::new()
            .trim(csv::Trim::All)
            .from_reader(s.as_bytes());
        let headers = reader.headers().map_err(|e| e.to_string())?;
        if headers.is_empty() || headers.len() > MAX_COLUMNS {
            return Err("Expected 1 to 64 named columns.".into());
        }
        let mut table = Table::default();
        for name in headers {
            if name.is_empty()
                || name.len() > 128
                || table.headers.iter().any(|s| s.eq_ignore_ascii_case(name))
            {
                return Err("Header names must be unique and 1 to 128 bytes.".into());
            }
            table.headers.push(name.to_owned());
        }
        for record in reader.records() {
            check(cancel)?;
            let record = record.map_err(|e| e.to_string())?;
            if record.iter().any(|s| s.len() > CELL_BYTES) {
                return Err("Field value exceeds 512 bytes.".into());
            }
            table.push(record.iter().map(str::to_owned).collect())?;
        }
        table.finish()
    }

    fn gpx(s: &str, cancel: &AtomicBool) -> Result<Self, String> {
        use quick_xml::{Reader, events::Event};
        let mut reader = Reader::from_str(s);
        reader.config_mut().expand_empty_elements = true;
        let mut stack = Vec::<String>::new();
        let mut table = Self {
            headers: vec!["lat".into(), "lon".into()],
            ..Self::default()
        };
        let mut point = None;
        let mut columns = HashMap::new();
        let mut root = false;
        let mut row = Vec::<String>::new();
        loop {
            check(cancel)?;
            match reader.read_event().map_err(|e| e.to_string())? {
                Event::Start(element) => {
                    if stack.len() >= 32 {
                        return Err("GPX nesting exceeds 32 levels.".into());
                    }
                    let name = std::str::from_utf8(element.local_name().as_ref())
                        .map_err(|e| e.to_string())?
                        .to_ascii_lowercase();
                    if name.is_empty() || name.len() > 128 {
                        return Err("Invalid GPX tag name.".into());
                    }
                    if stack.is_empty() {
                        if root || name != "gpx" {
                            return Err("Expected a single GPX document.".into());
                        }
                        root = true;
                    }
                    stack.push(name.clone());
                    if matches!(name.as_str(), "trkpt" | "wpt" | "rtept") {
                        if point.replace(stack.len()).is_some() {
                            return Err("Nested GPX points.".into());
                        }
                        row = vec![String::new(); table.headers.len()];
                        for attr in element.attributes() {
                            let attr = attr.map_err(|e| e.to_string())?;
                            let i = match attr.key.as_ref() {
                                b"lat" => 0,
                                b"lon" => 1,
                                _ => continue,
                            };
                            if attr.value.len() > 64 {
                                return Err("GPX coordinate too long.".into());
                            }
                            row[i] = std::str::from_utf8(&attr.value)
                                .map_err(|e| e.to_string())?
                                .to_owned();
                        }
                        if row[0].is_empty() || row[1].is_empty() {
                            return Err("Missing GPX point coordinates.".into());
                        }
                    }
                }
                Event::Text(text) => {
                    let Some(depth) = point else { continue };
                    let value = std::str::from_utf8(text.as_ref())
                        .map_err(|e| e.to_string())?
                        .trim();
                    if value.is_empty() || stack.len() <= depth {
                        continue;
                    }
                    let name = stack.last().ok_or("Unmatched GPX text.")?;
                    if stack.len() != depth + 1
                        && stack.get(depth).is_none_or(|s| s != "extensions")
                    {
                        continue;
                    }
                    if matches!(name.as_str(), "lat" | "lon") {
                        return Err("Ambiguous GPX coordinate field.".into());
                    }
                    if value.len() > CELL_BYTES {
                        return Err("GPX field too long.".into());
                    }
                    let i = if let Some(&i) = columns.get(name) {
                        i
                    } else {
                        let i = table.headers.len();
                        if i >= MAX_COLUMNS {
                            return Err("Too many GPX fields.".into());
                        }
                        table.headers.push(name.clone());
                        columns.insert(name.clone(), i);
                        row.push(String::new());
                        i
                    };
                    if !row[i].is_empty() {
                        return Err(format!("Duplicate GPX field {name}."));
                    }
                    row[i] = value.to_owned();
                }
                Event::End(_) => {
                    if point == Some(stack.len()) {
                        table.push(std::mem::take(&mut row))?;
                        point = None;
                    }
                    stack.pop().ok_or("Unexpected GPX closing tag.")?;
                }
                Event::DocType(_) | Event::GeneralRef(_) | Event::CData(_) => {
                    return Err("GPX DTDs, entity references and CDATA are unsupported.".into());
                }
                Event::Eof if stack.is_empty() => break,
                Event::Eof => return Err("Truncated GPX data.".into()),
                _ => {}
            }
        }
        table.finish()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn read(s: &str, gpx: bool) -> Result<Vec<Observation>, String> {
        let cancel = AtomicBool::new(false);
        let table = if gpx {
            Table::gpx(s, &cancel)?
        } else {
            Table::csv(s, &cancel)?
        };
        table.observations(Mapping::guess(&table), &cancel)
    }

    #[test]
    fn csv_mapping_supports_optional_metadata_and_different_metrics() {
        let s =
            "source_node_id,lon,lat,rssi_dbm,snr_db,time\n3,-179,40,-105,,yesterday\n,179,41,,5,";
        let points = read(s, false).unwrap();
        assert_eq!(points[0].source, Some(3));
        assert_eq!(points[0].timestamp.as_deref(), Some("yesterday"));
        assert_eq!(points[1].snr_db, Some(5.));
        assert_eq!(points[1].source, None);
        let t = Table::csv(s, &AtomicBool::new(false)).unwrap();
        let mut m = Mapping::guess(&t);
        assert!(t.observations(m, &AtomicBool::new(true)).is_err());
        m.longitude = m.latitude;
        assert!(t.observations(m, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn gpx_collects_sparse_extension_columns_without_moving_coordinates() {
        let s = r#"<gpx xmlns:r="urn:radio"><trk><trkseg><trkpt lon="2" lat="1"><time>2026-12-01T00:00:00Z</time><extensions><r:radio><r:rssi>-123</r:rssi></r:radio></extensions></trkpt></trkseg></trk><wpt lat="3" lon="4"><extensions><r:snr>6.5</r:snr></extensions></wpt></gpx>"#;
        let points = read(s, true).unwrap();
        assert_eq!(points[0].rssi_dbm, Some(-123.));
        assert_eq!(points[1].snr_db, Some(6.5));
        assert_eq!(points[0].snr_db, None);
        assert_eq!(points[1].lat, 3.);
    }

    #[test]
    fn rejects_bad_coordinates_duplicates_truncation_and_unsafe_xml() {
        for s in [
            "",
            "lat,lon,rssi\n0,0,",
            "lat,lon,rssi\n91,1,0",
            "lat,lon,rssi\nNaN,179,-80",
            "lon,lat,rssi\n1,2,Inf",
            "lon,lat,lat,rssi\n2,1,1,0",
            "lat,lon,rssi\n1,2",
        ] {
            assert!(read(s, false).is_err(), "{s}");
        }
        for s in [
            "<gpx>",
            "<gpx></gpx>",
            "<gpx><wpt lat='1' lon='2'><rssi>1</rssi></wpt>",
            "<!DOCTYPE gpx><gpx/>",
            "<gpx><trkpt lat='1' lon='2'><rssi>0</rssi><rssi>1</rssi></trkpt></gpx>",
        ] {
            assert!(read(s, true).is_err());
        }
    }
}
