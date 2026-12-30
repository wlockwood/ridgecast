//! Bounded preparation provenance, independent of catalog footprint estimates.

use super::{SurfaceError, SurfaceErrorCode, SurfaceResult};
use serde::{Deserialize, Serialize};

/// Cap on both the acquisitions kept and the failed nodes recorded across a report, so a
/// pathological or corrupt manifest cannot grow the report without bound.
pub const MAX_SOURCE_FAILURES: usize = 4096;

/// Which step of reading one EPT node failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Fetch,
    Reader,
    Decode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FailedNode {
    /// EPT node key, `depth-x-y-z`; `valid` requires exactly four numeric parts.
    pub key: String,
    /// Conservative XY footprint in the prepared overlay's local frame.
    pub bounds: [f64; 4],
    pub stage: FailureStage,
    pub error: SurfaceError,
    /// True when the failing bytes came from (or replaced) a cached copy.
    pub cached_candidate: bool,
    /// Read attempts made, 1 or 2; the second retries after invalidating a corrupt cache entry.
    pub attempts: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceBuildReport {
    /// Invariant checked by `PreparationReport::valid`:
    /// `selected = decoded + failed_nodes.len()`.
    pub selected_nodes: u64,
    /// Nodes read successfully, including those with no points in range.
    pub decoded_nodes: u64,
    /// Decoded nodes that contributed nothing (a subset of `decoded_nodes`).
    pub empty_nodes: u64,
    pub accepted_points: u64,
    /// Corrupt cache entries met; `recovered_nodes` of them were replaced by a refetch.
    pub cache_corruptions: u64,
    pub recovered_nodes: u64,
    pub failed_nodes: Vec<FailedNode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcquisitionReport {
    pub acquisition_id: String,
    pub nodes: SurfaceBuildReport,
    /// Failure before node extraction could supply detailed identities.
    pub failure: Option<SurfaceError>,
    /// Same `[min_x, max_x, min_y, max_y]` layout as `FailedNode::bounds`.
    pub requested_bounds: [f64; 4],
}

/// Per-acquisition provenance for one surface preparation; `complete` is false if any node or
/// acquisition failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PreparationReport {
    pub acquisitions: Vec<AcquisitionReport>,
}

impl PreparationReport {
    pub fn failed_nodes(&self) -> usize {
        self.acquisitions
            .iter()
            .map(|a| a.nodes.failed_nodes.len())
            .sum()
    }
    pub fn failed_acquisitions(&self) -> usize {
        self.acquisitions
            .iter()
            .filter(|a| a.failure.is_some())
            .count()
    }
    pub fn complete(&self) -> bool {
        self.failed_nodes() == 0 && self.failed_acquisitions() == 0
    }
    pub fn recovered_nodes(&self) -> u64 {
        self.acquisitions
            .iter()
            .map(|a| a.nodes.recovered_nodes)
            .sum()
    }
    /// Appends `report`, or fails with `SurfaceTooLarge` if it would exceed
    /// [`MAX_SOURCE_FAILURES`] acquisitions or failed nodes (or the id is over 1024 bytes).
    pub fn push(&mut self, report: AcquisitionReport) -> SurfaceResult<()> {
        if report.acquisition_id.len() > 1024
            || self.acquisitions.len() >= MAX_SOURCE_FAILURES
            || self
                .failed_nodes()
                .saturating_add(report.nodes.failed_nodes.len())
                > MAX_SOURCE_FAILURES
        {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "LiDAR preparation report exceeds its source limit",
            ));
        }
        self.acquisitions.try_reserve(1).map_err(|error| {
            SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, error.to_string())
        })?;
        self.acquisitions.push(report);
        Ok(())
    }
    /// Structural check for a report read back from disk: bounded sizes, finite ordered bounds,
    /// and consistent node counts. Persisted data is untrusted, so callers should discard a
    /// report that fails this.
    pub fn valid(&self) -> bool {
        let bounds_valid =
            |b: [f64; 4]| b.iter().all(|v| v.is_finite()) && b[0] <= b[1] && b[2] <= b[3];
        self.acquisitions.len() <= MAX_SOURCE_FAILURES
            && self.failed_nodes() <= MAX_SOURCE_FAILURES
            && self.acquisitions.iter().all(|a| {
                a.acquisition_id.len() <= 1024
                    && bounds_valid(a.requested_bounds)
                    && a.nodes.decoded_nodes <= a.nodes.selected_nodes
                    && a.nodes.empty_nodes <= a.nodes.decoded_nodes
                    && a.nodes
                        .decoded_nodes
                        .saturating_add(a.nodes.failed_nodes.len() as u64)
                        == a.nodes.selected_nodes
                    && a.nodes.recovered_nodes <= a.nodes.cache_corruptions
                    && a.nodes.cache_corruptions <= a.nodes.selected_nodes
                    && a.failure
                        .as_ref()
                        .is_none_or(|error| super::bounded_detail(&error.detail))
                    && a.nodes.failed_nodes.iter().all(|n| {
                        n.key.len() <= 64
                            && n.key.split('-').count() == 4
                            && n.key.split('-').all(|p| p.parse::<u32>().is_ok())
                            && (1..=2).contains(&n.attempts)
                            && bounds_valid(n.bounds)
                            && super::bounded_detail(&n.error.detail)
                    })
            })
    }

    /// Export a bounded diagnostic prefix. Full identities remain in the
    /// prepared manifest; callers disclose the omitted count alongside it.
    ///
    /// Keeps at most about `maximum` failures and skips acquisitions with nothing to report. An
    /// acquisition that failed with no node failures still spends one unit of the budget.
    /// Returns the prefix and how many failures were left out.
    pub fn diagnostic_prefix(&self, maximum: usize) -> (Self, usize) {
        let mut remaining = maximum;
        let mut acquisitions = Vec::new();
        for acquisition in &self.acquisitions {
            if remaining == 0 {
                break;
            }
            if acquisition.failure.is_none()
                && acquisition.nodes.failed_nodes.is_empty()
                && acquisition.nodes.recovered_nodes == 0
            {
                continue;
            }
            let mut nodes = SurfaceBuildReport {
                failed_nodes: Vec::new(),
                ..acquisition.nodes.clone_without_failures()
            };
            let keep = acquisition.nodes.failed_nodes.len().min(remaining);
            nodes
                .failed_nodes
                .extend(acquisition.nodes.failed_nodes.iter().take(keep).cloned());
            remaining -= keep.max(1);
            acquisitions.push(AcquisitionReport {
                acquisition_id: acquisition.acquisition_id.clone(),
                nodes,
                failure: acquisition.failure.clone(),
                requested_bounds: acquisition.requested_bounds,
            });
        }
        let report = Self { acquisitions };
        let omitted = (self.failed_nodes() + self.failed_acquisitions())
            .saturating_sub(report.failed_nodes() + report.failed_acquisitions());
        (report, omitted)
    }
    /// Approximate heap footprint, from capacities, for memory-budget accounting.
    pub fn decoded_bytes(&self) -> u64 {
        (self.acquisitions.capacity() * std::mem::size_of::<AcquisitionReport>()
            + self
                .acquisitions
                .iter()
                .map(|a| {
                    a.acquisition_id.capacity()
                        + a.failure.as_ref().map_or(0, |e| e.detail.capacity())
                        + a.nodes.failed_nodes.capacity() * std::mem::size_of::<FailedNode>()
                        + a.nodes
                            .failed_nodes
                            .iter()
                            .map(|n| n.key.capacity() + n.error.detail.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()) as u64
    }
}

impl SurfaceBuildReport {
    fn clone_without_failures(&self) -> Self {
        Self {
            selected_nodes: self.selected_nodes,
            decoded_nodes: self.decoded_nodes,
            empty_nodes: self.empty_nodes,
            accepted_points: self.accepted_points,
            cache_corruptions: self.cache_corruptions,
            recovered_nodes: self.recovered_nodes,
            failed_nodes: Vec::new(),
        }
    }
}

/// True for errors that must abort the whole surface instead of being recorded as one failed
/// node: cancel, offline, resource limits, and cache-write failures.
pub(crate) fn fatal(error: &SurfaceError) -> bool {
    matches!(
        error.code,
        SurfaceErrorCode::Canceled
            | SurfaceErrorCode::DownloadsOffline
            | SurfaceErrorCode::SurfaceTooLarge
            | SurfaceErrorCode::CacheSerializationFailed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_refresh_reports_accept_sanitized_truncated_details() {
        let error = SurfaceError::new(SurfaceErrorCode::PdalFailed, "λ".repeat(1000));
        assert_eq!(error.detail.chars().count(), 401);
        let mut report = PreparationReport::default();
        report
            .push(AcquisitionReport {
                acquisition_id: "long-provider-error".into(),
                nodes: SurfaceBuildReport {
                    selected_nodes: 1,
                    failed_nodes: vec![FailedNode {
                        key: "0-0-0-0".into(),
                        bounds: [0.0, 1.0, 0.0, 1.0],
                        stage: FailureStage::Decode,
                        error: error.clone(),
                        cached_candidate: true,
                        attempts: 2,
                    }],
                    ..Default::default()
                },
                failure: Some(error),
                requested_bounds: [0.0, 1.0, 0.0, 1.0],
            })
            .unwrap();
        let encoded = serde_json::to_vec(&report).unwrap();
        let decoded: PreparationReport = serde_json::from_slice(&encoded).unwrap();
        assert!(
            decoded.valid(),
            "sanitized errors must remain valid persisted provenance"
        );
        report.acquisitions[0]
            .failure
            .as_mut()
            .unwrap()
            .detail
            .push('x');
        assert!(
            !report.valid(),
            "oversized stored errors must still be rejected"
        );
        report.acquisitions[0].failure = None;
        report.acquisitions[0].nodes.failed_nodes[0].error.detail = "x".repeat(401);
        assert!(
            !report.valid(),
            "only the sanitizer's extra ellipsis is permitted"
        );
    }
}
