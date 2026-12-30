//! Optional local ITU-R P.837 annual one-minute R0.01 grid, 0.125° spacing.
use std::{
    io::{BufRead, BufReader, Read},
    sync::atomic::{AtomicBool, Ordering},
};
const ROWS: usize = 1441;
const COLS: usize = 2881;
const MAX_LINE: u64 = 128 * 1024;
const MAX_FILE: u64 = 96 * 1024 * 1024;

/// Ordered south to north and west to east, including both date-line edges.
pub struct RainMap(Vec<f32>);

impl RainMap {
    /// Read the uncompressed numeric matrix on a worker. Bound the line
    /// reader as well as total input so one missing newline cannot exhaust memory.
    pub fn load(path: &std::path::Path, cancel: &AtomicBool) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        Self::read(BufReader::new(file.take(MAX_FILE + 1)), cancel)
    }
    fn read(mut reader: impl BufRead, cancel: &AtomicBool) -> Result<Self, String> {
        let mut values = Vec::new();
        let mut line = String::new();
        let mut bytes = 0;
        let mut rows = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Canceled.".into());
            }
            line.clear();
            let n = reader
                .by_ref()
                .take(MAX_LINE)
                .read_line(&mut line)
                .map_err(|e| e.to_string())? as u64;
            if n == 0 {
                break;
            }
            bytes += n;
            if bytes > MAX_FILE || n == MAX_LINE {
                return Err("Rain map exceeds 96 MiB or a row exceeds the line limit.".into());
            }
            if line.trim().is_empty() {
                continue;
            }
            rows += 1;
            let mut count = 0;
            for token in line.split_ascii_whitespace() {
                count += 1;
                if rows > ROWS || count > COLS || token.len() > 32 {
                    return Err("Unexpected P.837 grid dimensions or value.".into());
                }
                let value = token
                    .parse::<f32>()
                    .ok()
                    .filter(|v| (0.0..=500.).contains(v))
                    .ok_or("Invalid P.837 rainfall rate.")?;
                values.push(value);
            }
            if count != COLS {
                return Err(format!("Expected {COLS} values in row {rows}."));
            }
        }
        if rows != ROWS {
            return Err(format!("Expected {ROWS} latitude rows."));
        }
        Ok(Self(values))
    }
    pub fn lookup(&self, lat: f64, lon: f64) -> Option<f64> {
        if !(-90.0..=90.).contains(&lat) || !(-180.0..=180.).contains(&lon) {
            return None;
        }
        let (y, x) = ((lat + 90.) * 8., (lon + 180.) * 8.);
        let (row, col) = ((y as usize).min(ROWS - 2), (x as usize).min(COLS - 2));
        let blend = |a: f64, b: f64, t: f64| a + (b - a) * t;
        let along = |i: usize| blend(self.0[i] as f64, self.0[i + 1] as f64, x - col as f64);
        let i = row * COLS + col;
        Some(blend(along(i), along(i + COLS), y - row as f64))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corners_interpolation_and_defensive_input() {
        let mut values = vec![0.; ROWS * COLS];
        values[0] = 4.;
        values[1] = 8.;
        values[COLS] = 12.;
        values[COLS + 1] = 16.;
        values[ROWS * COLS - 1] = 20.;
        let grid = RainMap(values);
        assert_eq!(grid.lookup(-90., -180.), Some(4.));
        assert_eq!(grid.lookup(90., 180.), Some(20.));
        assert_eq!(grid.lookup(-89.9375, -179.9375), Some(10.));
        assert_eq!(grid.lookup(f64::NAN, 0.), None);
        for line in ["1 2", "NaN", ""] {
            assert!(RainMap::read(line.as_bytes(), &AtomicBool::new(false)).is_err());
        }
        assert!(
            RainMap::read(&b"0"[..], &AtomicBool::new(true))
                .err()
                .unwrap()
                .contains("Canceled")
        );
    }
}
