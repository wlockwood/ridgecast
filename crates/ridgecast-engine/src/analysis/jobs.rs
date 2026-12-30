use super::snapshot::ScenarioRevision;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Shared cancel flag. Clones observe the same flag, so the UI thread can `cancel()` while a
/// worker polls `check()` inside its long loops. One-way: a canceled token never resets.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn flag(&self) -> &Arc<AtomicBool> {
        &self.0
    }

    pub fn is_canceled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// `Err(Canceled)` once canceled, for use with `?` at loop heads.
    pub fn check(&self) -> Result<(), AnalysisError> {
        if self.is_canceled() {
            Err(AnalysisError::Canceled)
        } else {
            Ok(())
        }
    }
}

/// Progress report from a running analysis. Not yet emitted by the analysis modules.
#[derive(Clone, Debug)]
pub struct AnalysisProgress {
    pub phase: &'static str,
    pub completed: u64,
    /// `None` when the amount of work is not known up front.
    pub total: Option<u64>,
}

/// Which analysis a cache entry belongs to.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum AnalysisKind {
    BackboneConnectivity,
    CriticalNodes,
    BestRoute,
    IndependentRoutes,
    NodeFailure,
    FullNMinusOne,
    ServiceImpact,
    CandidateRanking,
    Throughput,
}

/// Identity of a cacheable result: it is reusable only when every field matches.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct AnalysisCacheKey {
    pub scenario_revision: ScenarioRevision,
    pub analysis_kind: AnalysisKind,
    pub link_policy_hash: u64,
    pub coverage_profile_hash: Option<u64>,
    pub demand_dataset_hash: Option<u64>,
    pub parameter_hash: u64,
}

/// Why an analysis produced no result. `Canceled` is the normal outcome of a user cancel, not a
/// failure to report.
#[derive(Debug)]
pub enum AnalysisError {
    Canceled,
    /// The request itself is malformed (bad index, over a limit).
    InvalidInput(String),
    /// A prerequisite is absent (no backbone hub, coverage not calculated).
    MissingData(String),
    ComputationFailed(String),
}

impl std::fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AnalysisError::Canceled => write!(f, "Analysis canceled"),
            AnalysisError::InvalidInput(e) => write!(f, "Invalid input: {}", e),
            AnalysisError::MissingData(e) => write!(f, "Missing data: {}", e),
            AnalysisError::ComputationFailed(e) => write!(f, "Computation failed: {}", e),
        }
    }
}

impl std::error::Error for AnalysisError {}

// Uninhabited placeholders, unused today; the live request type is
// `headless::analyze::AnalysisRequest`.
pub enum AnalysisRequest {}
pub enum AnalysisResult {}

/// Timing and provenance of one run, for diagnostics. Not yet populated by the analysis modules.
#[derive(Clone, Debug, Default)]
pub struct AnalysisTelemetry {
    pub start_time: Option<std::time::Instant>,
    pub duration_ms: u64,
    pub used_cached_propagation: bool,
    pub accuracy_mode: &'static str,
}
