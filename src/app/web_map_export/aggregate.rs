//! Coverage-only wire format. No network model, original labels, ownership colors,
//! exact signal values or layer records cross this serialization boundary.

use crate::coverage_bands::{MISSING_TERRAIN_RGBA, SignalBand, signal_band};
use crate::export_job::ExportControl;
use crate::jobs::CoverageMode;
use serde::Serialize;

use super::WebMapExportError;
use super::model::{BoundsAccumulator, CoverageInput, MERCATOR_LATITUDE_LIMIT, wrap_longitude};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AggregateOptions {
    pub remote_background: bool,
}

#[derive(Serialize)]
pub(super) struct AggregateMapV1 {
    schema_version: u32,
    pub bounds: [[f64; 2]; 2],
    pub direction: &'static str,
    pub grid_resolution_m: f64,
    pub cutoff_db: f64,
    units: &'static str,
    pub remote_background: bool,
    pub legend: Vec<LegendEntry>,
    pub cells: Vec<AggregateCell>,
}

#[derive(Serialize)]
pub(super) struct AggregateCell {
    polygon: [[f64; 2]; 6],
    pub band: &'static str,
}

#[derive(Serialize)]
pub(super) struct LegendEntry {
    pub band: &'static str,
    pub label: String,
    rgba: [u8; 4],
}

// Bound the geometry and browser path count independently of serialized size.
const MAX_CELLS: usize = 100_000;
const UNKNOWN: &str = "Unknown";

impl AggregateMapV1 {
    pub(super) fn summary(&self) -> String {
        let [[west, south], [east, north]] = self.bounds;
        let bands = self
            .legend
            .iter()
            .map(|entry| {
                let count = self
                    .cells
                    .iter()
                    .filter(|cell| cell.band == entry.band)
                    .count();
                format!("{} ({count})", entry.label)
            })
            .collect::<Vec<_>>()
            .join(" · ");
        format!(
            "{} · {} cells · {} m radius · {} dB cutoff\nCell boundaries from {south:.6}°, {west:.6}° to {north:.6}°, {east:.6}° (latitude, longitude)\n{bands}",
            self.direction,
            self.cells.len(),
            self.grid_resolution_m,
            self.cutoff_db
        )
    }
}

pub(super) fn aggregate_payload(
    source: &CoverageInput,
    options: &AggregateOptions,
    control: &ExportControl,
) -> Result<AggregateMapV1, WebMapExportError> {
    let colors = source.metadata.colors;
    let grid_resolution_m = source.metadata.grid_resolution_m;
    let cutoff_db = source.fade_threshold_db;
    if ![
        grid_resolution_m,
        cutoff_db,
        colors.good,
        colors.fair,
        colors.marginal,
    ]
    .into_iter()
    .all(f64::is_finite)
        || grid_resolution_m <= 0.0
        || colors.good < colors.fair
        || colors.fair < colors.marginal
    {
        return Err(WebMapExportError::Failed(
            "Invalid coverage grid or band thresholds.".into(),
        ));
    }
    let mut cells = Vec::new();
    let mut bounds = BoundsAccumulator::default();
    for cell in &source.cells {
        if control.canceled() {
            return Err(WebMapExportError::Canceled);
        }
        let band = if cell.unavailable_offline || !cell.snr_db.is_finite() {
            UNKNOWN
        } else if cell.snr_db < cutoff_db {
            continue;
        } else {
            signal_band(cell.snr_db, colors.good, colors.fair, colors.marginal).label()
        };
        if cells.len() == MAX_CELLS {
            return Err(WebMapExportError::Limit("Coverage only supports up to 100,000 cells. Choose fewer radios, a shorter range or a larger cell radius.".into()));
        }
        if cell.polygon.len() != 6
            || cell.polygon.iter().any(|&(lat, lon)| {
                !(-MERCATOR_LATITUDE_LIMIT..=MERCATOR_LATITUDE_LIMIT).contains(&lat)
                    || !(-540.0..=540.0).contains(&lon)
            })
        {
            return Err(WebMapExportError::Failed(
                "Coverage contains invalid geometry or extends outside Web Mercator.".into(),
            ));
        }
        let polygon = std::array::from_fn(|index| {
            let (lat, lon) = cell.polygon[index];
            let point = [wrap_longitude(lon), lat];
            bounds.add(point);
            point
        });
        cells.push(AggregateCell { polygon, band });
    }
    if cells.is_empty() {
        return Err(WebMapExportError::Failed(
            "No coverage cells to share. Check the selected radios, range and fade margin cutoff."
                .into(),
        ));
    }
    let mut legend: Vec<_> = SignalBand::ALL
        .into_iter()
        .zip([
            format!("Good ≥ {} dB", colors.good),
            format!("Fair ≥ {} dB", colors.fair),
            format!("Marginal > {} dB", colors.marginal),
            format!("Poor ≤ {} dB", colors.marginal),
        ])
        .map(|(band, label)| {
            let (r, g, b) = band.rgb();
            LegendEntry {
                band: band.label(),
                label,
                rgba: [r, g, b, 255],
            }
        })
        .collect();
    legend.push(LegendEntry {
        band: UNKNOWN,
        label: "Unknown · no estimate".into(),
        rgba: MISSING_TERRAIN_RGBA.into(),
    });
    let direction = match source.metadata.mode {
        CoverageMode::TxCoverage => "Downlink (TX)",
        CoverageMode::RxCoverage => "Uplink (RX)",
        CoverageMode::TwoWayCoverage => "Two-way",
    };
    Ok(AggregateMapV1 {
        schema_version: 1,
        bounds: bounds.finish(),
        direction,
        grid_resolution_m,
        cutoff_db,
        units: "dB",
        remote_background: options.remote_background,
        legend,
        cells,
    })
}
