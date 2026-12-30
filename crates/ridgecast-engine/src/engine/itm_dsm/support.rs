//! Interpretation and display of durable cell evidence. Numeric height alone
//! never establishes ground support; zero is a valid height when supported.

use super::geometry::{CellSupport, GroundMethod, ObstructionRaster, SupportRaster, SurfaceMethod};
use crate::engine::propagation::GroundPolicy;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportRejection {
    FailedSource,
    MissingGround,
    UnclassifiedGround,
    UnknownGround,
    DistantGround,
    MissingSurface,
    MissingHeight,
    DistantSurface,
}

impl std::fmt::Display for SupportRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FailedSource => "target or contributing support overlaps a failed source",
            Self::MissingGround => "ground support is missing",
            Self::UnclassifiedGround => "ground is estimated from unclassified minimum returns",
            Self::UnknownGround => "ground provenance is unknown",
            Self::DistantGround => {
                "classified ground support exceeds 300 m or has unknown distance"
            }
            Self::MissingSurface => "top-of-surface support is missing",
            Self::MissingHeight => "normalized obstruction height is unavailable",
            Self::DistantSurface => {
                "filled surface support exceeds two diagonal cells or has unknown distance"
            }
        })
    }
}

/// Why a cell's support cannot be trusted under `policy`, or `None` if it is usable. Failure and
/// missing-support checks apply to every policy; the legacy policy skips the provenance and
/// distance limits (300 m ground, two diagonal cells of surface fill).
pub(super) fn rejection(
    cell: CellSupport,
    resolution_m: f64,
    policy: GroundPolicy,
) -> Option<SupportRejection> {
    use GroundMethod as G;
    use SurfaceMethod as S;
    if cell.failure_flags() != 0 {
        return Some(SupportRejection::FailedSource);
    }
    if cell.ground_method() == G::Missing {
        return Some(SupportRejection::MissingGround);
    }
    if cell.surface_method() == S::Missing {
        return Some(SupportRejection::MissingSurface);
    }
    if policy == GroundPolicy::LegacyMinimumReturnV1 {
        return None;
    }
    match cell.ground_method() {
        G::ClassifiedObserved => {}
        G::ClassifiedFocal | G::ClassifiedBracketed => {
            if !cell
                .ground_distance_m()
                .is_some_and(|distance| distance <= 300.0)
            {
                return Some(SupportRejection::DistantGround);
            }
        }
        G::MinimumReturnObserved | G::MinimumReturnFocal | G::MinimumReturnBracketed => {
            return Some(SupportRejection::UnclassifiedGround);
        }
        G::UnknownLegacy => return Some(SupportRejection::UnknownGround),
        G::Missing => return Some(SupportRejection::MissingGround),
    }
    // One extra decimeter allows upward quantization of two diagonal steps.
    if cell.surface_method() == S::Focal
        && !cell
            .surface_distance_m()
            .is_some_and(|distance| distance <= 2.0 * std::f64::consts::SQRT_2 * resolution_m + 0.1)
    {
        return Some(SupportRejection::DistantSurface);
    }
    None
}

/// Explicit evidence, with saturated counts (255 means at least 255) and
/// upward-rounded source-cell distance bounds, never statistical confidence.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct SupportDiagnostic {
    pub ground_method: GroundMethod,
    pub surface_method: SurfaceMethod,
    pub direct_surface_returns: u8,
    pub direct_ground_returns: u8,
    pub ground_donor_cells: u8,
    pub ground_source_distance_m: Option<f64>,
    pub surface_source_distance_m: Option<f64>,
    pub failed_source_overlap: bool,
    pub inferred_from_failed_source: bool,
    pub policy: GroundPolicy,
    pub rejection: Option<SupportRejection>,
}

impl SupportDiagnostic {
    pub(super) fn new(cell: CellSupport, resolution_m: f64, policy: GroundPolicy) -> Self {
        Self {
            ground_method: cell.ground_method(),
            surface_method: cell.surface_method(),
            direct_surface_returns: cell.surface_returns,
            direct_ground_returns: cell.ground_returns,
            ground_donor_cells: cell.ground_donor_cells,
            ground_source_distance_m: cell.ground_distance_m(),
            surface_source_distance_m: cell.surface_distance_m(),
            failed_source_overlap: cell.failure_flags() & CellSupport::FAILED_SOURCE != 0,
            inferred_from_failed_source: cell.failure_flags() & CellSupport::FAILED_DONOR != 0,
            policy,
            rejection: rejection(cell, resolution_m, policy),
        }
    }
}

impl std::fmt::Display for SupportDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = |value: u8| {
            if value == u8::MAX {
                "255+".into()
            } else {
                value.to_string()
            }
        };
        let distance =
            |value: Option<f64>| value.map_or_else(|| "unknown".into(), |v| format!("{v:.1} m"));
        let ground = match self.ground_method {
            GroundMethod::Missing => "missing",
            GroundMethod::ClassifiedObserved => "classified, observed",
            GroundMethod::ClassifiedFocal => "classified, locally averaged",
            GroundMethod::ClassifiedBracketed => {
                "classified, interpolated between surrounding cells"
            }
            GroundMethod::MinimumReturnObserved => "minimum-return estimate",
            GroundMethod::MinimumReturnFocal => "minimum-return estimate, locally averaged",
            GroundMethod::MinimumReturnBracketed => {
                "minimum-return estimate, interpolated between surrounding cells"
            }
            GroundMethod::UnknownLegacy => "unknown provenance",
        };
        let surface = match self.surface_method {
            SurfaceMethod::Missing => "missing",
            SurfaceMethod::Observed => "observed",
            SurfaceMethod::Focal => "locally averaged",
        };
        write!(
            f,
            "Ground {}: {} direct returns, {} donor cells, source bound {}; surface {}: {} direct returns, source bound {}. {}",
            ground,
            count(self.direct_ground_returns),
            count(self.ground_donor_cells),
            distance(self.ground_source_distance_m),
            surface,
            count(self.direct_surface_returns),
            distance(self.surface_source_distance_m),
            self.rejection.map_or_else(
                || "Usable under selected policy".into(),
                |reason| format!("Categorical fallback: {reason}")
            )
        )
    }
}

/// Counts stored cells, including overlapping crops/acquisitions. This is not
/// unique geographic coverage. Persisted so UI status never scans pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportSummary {
    pub cells: u64,
    /// Indexed by the stable GroundMethod tag.
    pub ground_methods: [u64; 8],
    /// Indexed by the stable SurfaceMethod tag.
    pub surface_methods: [u64; 3],
    pub failed_cells: u64,
    pub conservative_usable_cells: u64,
    pub legacy_usable_cells: u64,
}

impl SupportSummary {
    /// Tallies every cell of `support`; usable-cell counts skip cells whose obstruction level is
    /// NODATA. Both rasters must share one grid (cells are zipped).
    pub(super) fn add_raster(&mut self, support: &SupportRaster, obstruction: &ObstructionRaster) {
        for (cell, &level) in support.cells.iter().zip(&obstruction.levels) {
            self.cells += 1;
            self.ground_methods[cell.ground_method() as usize] += 1;
            self.surface_methods[cell.surface_method() as usize] += 1;
            self.failed_cells += u64::from(cell.failure_flags() != 0);
            if level != super::geometry::OBSTRUCTION_NODATA {
                self.conservative_usable_cells += u64::from(
                    rejection(*cell, support.resolution_m, GroundPolicy::ConservativeV1).is_none(),
                );
                self.legacy_usable_cells += u64::from(
                    rejection(
                        *cell,
                        support.resolution_m,
                        GroundPolicy::LegacyMinimumReturnV1,
                    )
                    .is_none(),
                );
            }
        }
    }

    pub(super) fn add(&mut self, other: &Self) {
        self.cells = self.cells.saturating_add(other.cells);
        for (count, value) in self.ground_methods.iter_mut().zip(other.ground_methods) {
            *count = count.saturating_add(value);
        }
        for (count, value) in self.surface_methods.iter_mut().zip(other.surface_methods) {
            *count = count.saturating_add(value);
        }
        self.failed_cells = self.failed_cells.saturating_add(other.failed_cells);
        self.conservative_usable_cells = self
            .conservative_usable_cells
            .saturating_add(other.conservative_usable_cells);
        self.legacy_usable_cells = self
            .legacy_usable_cells
            .saturating_add(other.legacy_usable_cells);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reopened_cell(record: [u8; 8]) -> CellSupport {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("support.bin");
        let mut bytes = b"RCSUPP01".to_vec();
        bytes.extend(1_u64.to_le_bytes());
        bytes.extend(1_u64.to_le_bytes());
        for value in [0.0_f64, 0.0, 1.0] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend(record);
        std::fs::write(&path, bytes).unwrap();
        let obstruction = ObstructionRaster {
            width: 1,
            height: 1,
            origin_x: 0.0,
            origin_y: 0.0,
            resolution_m: 1.0,
            levels: vec![0],
        };
        crate::engine::lidar::geometry::read_support_raster(&path, &obstruction)
            .unwrap()
            .cells[0]
    }

    #[test]
    fn ground_policy_reopened_bounds_unknown_and_failure_flags_keep_honest_evidence() {
        // Independently encoded classified interpolation at exactly 300 m.
        let mut bytes = [3 | 8, 1, 0, 2, 184, 11, 0, 0];
        let boundary = reopened_cell(bytes);
        assert_eq!(rejection(boundary, 1.0, GroundPolicy::ConservativeV1), None);
        bytes[4] += 1;
        let distant = reopened_cell(bytes);
        assert_eq!(
            rejection(distant, 1.0, GroundPolicy::ConservativeV1),
            Some(SupportRejection::DistantGround)
        );
        assert_eq!(
            rejection(distant, 1.0, GroundPolicy::LegacyMinimumReturnV1),
            None
        );
        // DSM source bound is two diagonal cell offsets, rounded up to 2.9 m.
        let filled = reopened_cell([2 | 16, 0, 0, 2, 10, 0, 29, 0]);
        assert_eq!(rejection(filled, 1.0, GroundPolicy::ConservativeV1), None);
        let remote_surface = reopened_cell([2 | 16, 0, 0, 2, 10, 0, 30, 0]);
        assert_eq!(
            rejection(remote_surface, 1.0, GroundPolicy::ConservativeV1),
            Some(SupportRejection::DistantSurface)
        );
        let unknown = reopened_cell([7 | 8, 255, 0, 0, 255, 255, 0, 0]);
        assert_eq!(
            rejection(unknown, 1.0, GroundPolicy::ConservativeV1),
            Some(SupportRejection::UnknownGround)
        );
        assert_eq!(
            rejection(unknown, 1.0, GroundPolicy::LegacyMinimumReturnV1),
            None
        );
        assert!(
            SupportDiagnostic::new(unknown, 1.0, GroundPolicy::ConservativeV1)
                .to_string()
                .contains("255+")
        );
        for flag in [CellSupport::FAILED_SOURCE, CellSupport::FAILED_DONOR] {
            let failed = reopened_cell([1 | 8 | flag, 1, 1, 1, 0, 0, 0, 0]);
            for policy in GroundPolicy::ALL {
                assert_eq!(
                    rejection(failed, 1.0, policy),
                    Some(SupportRejection::FailedSource)
                );
                let diagnostic = SupportDiagnostic::new(failed, 1.0, policy);
                assert_eq!(diagnostic.ground_method, GroundMethod::ClassifiedObserved);
                assert_eq!(diagnostic.direct_ground_returns, 1);
                assert_eq!(diagnostic.ground_source_distance_m, Some(0.0));
            }
        }
    }
}
