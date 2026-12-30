//! Retaining a coverage result so later operations can use it.
//!
//! A coverage run can take minutes and produce up to 250,000 cells. Several
//! operations need those cells rather than the summary: exporting a map, ranking
//! sites by the coverage they would *add*, and the analyses that need a coverage
//! index. Recomputing for each would be absurd, and returning them through JSON
//! so a caller could hand them back would be tens of megabytes each way.
//!
//! So a finished run keeps its cells here, under a [`CoverageId`] the caller
//! passes to whatever needs them.
//!
//! # Why the budget is in cells, not artifacts
//!
//! A run can produce anywhere from a few hundred cells to the full budget.
//! Retention is bounded by the total number of cells across all artifacts.

use super::session::{Bounds, SessionId};
use crate::graph::models::NodeId;
use crate::jobs::{CoverageMergeMode, HexCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Total cells retained across all coverage artifacts.
///
/// A cell is about 150 bytes with its polygon, before retained per-radio details.
pub const MAX_RETAINED_CELLS: usize = 600_000;

/// Handle for a retained coverage result. Opaque: do not parse it.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct CoverageId(String);

impl CoverageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Rebuilds a handle from a string a client is handing back.
    ///
    /// The type is opaque so that nothing *infers* anything from the value, but
    /// a client necessarily returns handles as plain strings, and they have to
    /// be turned back into one somewhere. Doing it here, by name, beats the
    /// round-trip through Serde it replaces: that could only ever fail if this
    /// type stopped being a plain string, and the call site expressed that with
    /// an `unreachable!` — a panic waiting for a future validating
    /// `Deserialize`. An unknown handle is then rejected by lookup, which is
    /// where a "no such handle" error belongs.
    pub fn from_client_string(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// A stand-in for the `id` field of an artifact being built.
    ///
    /// [`CoverageStore::store`] mints the real handle, so a caller assembling an
    /// artifact has nothing sensible to put there. This exists so that caller does
    /// not invent a handle format of its own, which would then be wrong.
    pub fn placeholder() -> Self {
        Self("unassigned".to_string())
    }
}

impl std::fmt::Display for CoverageId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A retained coverage result: the cells plus everything a later operation needs
/// to interpret them.
///
/// The metadata is not decoration. Exporting needs the resolution to size a
/// raster; ranking sites by added coverage needs the resolution and the band
/// thresholds to build a cutoff; the coverage-index analyses need to know whether
/// the cells carry per-node margins at all.
pub struct CoverageArtifact {
    pub id: CoverageId,
    /// The network this was computed from. A caller that has since edited the
    /// session should recompute rather than reuse this.
    pub session_id: SessionId,
    pub cells: Vec<HexCell>,
    pub resolution_m: f64,
    pub range_m: f64,
    pub snr_good: f64,
    pub snr_fair: f64,
    pub snr_marginal: f64,
    pub merge_mode: CoverageMergeMode,
    /// Transmitters the run covered.
    pub node_ids: Vec<NodeId>,
    pub created_unix: u64,
    /// The extent the cells span, or `None` when there are none.
    pub bounds: Option<Bounds>,
    /// Immutable RF/network/data identity for guarded reuse and durable storage.
    pub provenance: Option<super::coverage_archive::CoverageProvenance>,
}

/// Summarised rather than derived: the cells can number 250,000, and a derived
/// `Debug` would dump all of them into a test failure or a log line.
impl std::fmt::Debug for CoverageArtifact {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoverageArtifact")
            .field("id", &self.id)
            .field("session_id", &self.session_id)
            .field("cells", &self.cells.len())
            .field("resolution_m", &self.resolution_m)
            .field("merge_mode", &self.merge_mode)
            .finish_non_exhaustive()
    }
}

impl CoverageArtifact {
    /// Pin a retained handle to standalone inspection and export. A caller
    /// must load the original file again to attempt a new attachment.
    pub fn restrict_to_history(&mut self, reason: &str) {
        if let Some(identity) = &mut self.provenance {
            identity.historical.get_or_insert_with(|| reason.into());
        }
    }

    /// Whether the cells carry per-node fade margins.
    ///
    /// Only the Best Unit family of merge modes and two-way-coverage runs (per the stored
    /// provenance) retain them, and the coverage-index analyses are useless without them: they
    /// would build an empty index and report that nothing is covered.
    pub fn has_node_margins(&self) -> bool {
        self.provenance
            .as_ref()
            .is_some_and(|p| p.direction == crate::jobs::CoverageMode::TwoWayCoverage)
            || matches!(
                self.merge_mode,
                CoverageMergeMode::BestUnit
                    | CoverageMergeMode::Redundancy
                    | CoverageMergeMode::UniqueCoverage
            )
    }

    /// Cells that carry a usable prediction.
    pub fn usable_cells(&self) -> impl Iterator<Item = &HexCell> {
        self.cells.iter().filter(|cell| !cell.unavailable_offline)
    }

    /// `(lat, lon, fade_margin_db)` for every usable cell.
    ///
    /// The shape the site finder's existing-coverage filter wants.
    pub fn margin_points(&self) -> Vec<(f64, f64, f32)> {
        self.usable_cells()
            .map(|cell| {
                let (lat, lon) = cell.center();
                (lat, lon, cell.snr_db as f32)
            })
            .collect()
    }

    fn summary(&self) -> CoverageSummary {
        CoverageSummary {
            coverage_id: self.id.clone(),
            session_id: self.session_id.clone(),
            cell_count: self.cells.len(),
            resolution_m: self.resolution_m,
            range_m: self.range_m,
            node_count: self.node_ids.len(),
            merge_mode: format!("{:?}", self.merge_mode),
            has_node_margins: self.has_node_margins(),
            bounds: self.bounds,
            created_utc: crate::timestamp::format_utc(self.created_unix),
        }
    }
}

/// What a caller is told about a retained result.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageSummary {
    pub coverage_id: CoverageId,
    pub session_id: SessionId,
    pub cell_count: usize,
    pub resolution_m: f64,
    pub range_m: f64,
    pub node_count: usize,
    pub merge_mode: String,
    /// Whether this result can drive the analyses that need a coverage index.
    pub has_node_margins: bool,
    pub bounds: Option<Bounds>,
    pub created_utc: String,
}

type ArtifactMap = HashMap<CoverageId, Arc<CoverageArtifact>>;

/// A worker retains both a rejected result and any displaced results until
/// after the session, coverage store and job locks have been released.
pub struct PreparedCoverage {
    candidate: Option<Arc<CoverageArtifact>>,
    displaced: Vec<Arc<CoverageArtifact>>,
}

/// The coverage results a caller currently has retained.
#[derive(Default)]
pub struct CoverageStore {
    // Lock order is always `artifacts` then `order`; every method that takes both follows it.
    artifacts: Mutex<ArtifactMap>,
    /// Insertion order, so the oldest can be evicted.
    order: Mutex<Vec<CoverageId>>,
    next: AtomicU64,
}

impl CoverageStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_artifacts(&self) -> Result<MutexGuard<'_, ArtifactMap>, String> {
        self.artifacts
            .lock()
            .map_err(|_| "the coverage store is poisoned; restart the server".to_string())
    }

    fn lock_order(&self) -> Result<MutexGuard<'_, Vec<CoverageId>>, String> {
        self.order
            .lock()
            .map_err(|_| "the coverage store is poisoned; restart the server".to_string())
    }

    /// Retains a result and returns its handle.
    ///
    /// Evicts the oldest results if this pushes the total cells held over
    /// [`MAX_RETAINED_CELLS`]. The result just stored is never evicted, even if it
    /// alone exceeds the budget: refusing to keep what a caller just paid minutes
    /// for would be worse than briefly exceeding a memory target.
    pub fn store(&self, artifact: CoverageArtifact) -> Result<CoverageId, String> {
        self.store_inner(&mut self.prepare(artifact), None, |_| true, false)
    }

    /// Commit only while the validated session is still open and unchanged.
    /// Archive jobs already hold the job lock, so all nested acquisitions
    /// are non-blocking. Release the session before any eviction work.
    pub fn store_checked(
        &self,
        prepared: &mut PreparedCoverage,
        sessions: Option<&super::SessionStore>,
        current: impl FnOnce(&super::Session) -> bool,
    ) -> Result<CoverageId, String> {
        self.store_inner(prepared, sessions, current, true)
    }

    pub fn prepare(&self, mut artifact: CoverageArtifact) -> PreparedCoverage {
        // Deliberately not "coverage-N": that is what a coverage *job* is called,
        // and two handle spaces sharing a string invites passing one where the
        // other is expected.
        let ordinal = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        static PROCESS_INSTANCE: std::sync::LazyLock<u128> = std::sync::LazyLock::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        });
        static NEXT_HANDLE: AtomicU64 = AtomicU64::new(0);
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        let id = CoverageId(format!(
            "covmap-{}-{}-{handle}-{ordinal}",
            std::process::id(),
            *PROCESS_INSTANCE
        ));
        artifact.id = id;
        PreparedCoverage {
            candidate: Some(Arc::new(artifact)),
            displaced: Vec::new(),
        }
    }

    fn store_inner(
        &self,
        prepared: &mut PreparedCoverage,
        sessions: Option<&super::SessionStore>,
        current: impl FnOnce(&super::Session) -> bool,
        nonblocking: bool,
    ) -> Result<CoverageId, String> {
        let artifact = prepared
            .candidate
            .as_ref()
            .ok_or("Coverage already published.")?;
        let id = artifact.id.clone();
        let (mut artifacts, mut order) = if nonblocking {
            let busy = "Coverage store busy. Retry the load.";
            (
                self.artifacts.try_lock().map_err(|_| busy)?,
                self.order.try_lock().map_err(|_| busy)?,
            )
        } else {
            (self.lock_artifacts()?, self.lock_order()?)
        };
        let mut insert = || {
            artifacts.insert(id.clone(), artifact.clone());
            order.push(id.clone());
        };
        if let Some(sessions) = sessions {
            sessions.try_publish(&artifact.session_id, |live| {
                if !current(live) {
                    return Err(
                        "Coverage inputs changed before publication. Retry the load.".into(),
                    );
                }
                insert();
                Ok(())
            })?;
        } else {
            insert();
        }
        prepared.candidate = None;
        prepared.displaced =
            evict_over_budget(&mut artifacts, &mut order, std::slice::from_ref(&id));
        Ok(id)
    }

    /// Publish a comparison together so its views cannot evict each other.
    /// The worker drops any displaced data after releasing the job lock.
    pub fn store_group(
        &self,
        prepared: &mut [PreparedCoverage],
    ) -> Result<Vec<CoverageId>, String> {
        let mut artifacts = self
            .artifacts
            .try_lock()
            .map_err(|_| "Coverage store busy. Retry the job.")?;
        let mut order = self
            .order
            .try_lock()
            .map_err(|_| "Coverage store busy. Retry the job.")?;
        let candidates = prepared
            .iter()
            .map(|item| item.candidate.as_ref().ok_or("Coverage already published."))
            .collect::<Result<Vec<_>, _>>()?;
        if candidates
            .iter()
            .map(|item| item.cells.len())
            .sum::<usize>()
            > crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS
        {
            return Err("The coverage comparison exceeds the retained cell limit. Use a coarser hex radius or fewer modes.".into());
        }
        let ids = candidates
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        for (id, item) in ids.iter().zip(prepared.iter_mut()) {
            if let Some(candidate) = item.candidate.take() {
                artifacts.insert(id.clone(), candidate);
                order.push(id.clone());
            }
        }
        if let Some(first) = prepared.first_mut() {
            first.displaced = evict_over_budget(&mut artifacts, &mut order, &ids);
        }
        Ok(ids)
    }

    /// The retained result for `id`.
    pub fn get(&self, id: &CoverageId) -> Result<Arc<CoverageArtifact>, String> {
        self.lock_artifacts()?.get(id).cloned().ok_or_else(|| {
            format!(
                "no retained coverage {id}. It may have been evicted to stay within the memory \
                 budget; use list_coverage to see what is held, or run the coverage again."
            )
        })
    }

    /// Every retained result, newest first.
    pub fn list(&self) -> Result<Vec<CoverageSummary>, String> {
        let artifacts = self.lock_artifacts()?;
        let order = self.lock_order()?;
        Ok(order
            .iter()
            .rev()
            .filter_map(|id| artifacts.get(id))
            .map(|artifact| artifact.summary())
            .collect())
    }

    /// Drops one retained result. Returns whether it was there.
    pub fn drop_one(&self, id: &CoverageId) -> Result<bool, String> {
        let mut artifacts = self.lock_artifacts()?;
        let mut order = self.lock_order()?;
        let removed = artifacts.remove(id).is_some();
        order.retain(|held| held != id);
        Ok(removed)
    }

    /// Total cells held, for reporting memory pressure to a caller.
    pub fn retained_cells(&self) -> usize {
        self.lock_artifacts()
            .map(|artifacts| {
                artifacts
                    .values()
                    .map(|artifact| artifact.cells.len())
                    .sum()
            })
            .unwrap_or(0)
    }
}

/// Drops the oldest results until the total cells held fit the budget.
///
/// `keep` is never evicted; see [`CoverageStore::store`].
fn evict_over_budget(
    artifacts: &mut ArtifactMap,
    order: &mut Vec<CoverageId>,
    keep: &[CoverageId],
) -> Vec<Arc<CoverageArtifact>> {
    let mut total: usize = artifacts
        .values()
        .map(|artifact| artifact.cells.len())
        .sum();
    let mut evicted = Vec::new();
    if total > MAX_RETAINED_CELLS {
        order.retain(|id| {
            if keep.contains(id) || total <= MAX_RETAINED_CELLS {
                return true;
            }
            if let Some(old) = artifacts.remove(id) {
                total -= old.cells.len();
                evicted.push(old);
            }
            false
        });
    }
    evicted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(lat: f64, lon: f64, snr_db: f64, unavailable: bool) -> HexCell {
        HexCell {
            // A degenerate two-point polygon is enough: `center` averages them.
            polygon: vec![(lat, lon), (lat, lon)],
            color_rgba: (0, 0, 0, 0),
            snr_db,
            unavailable_offline: unavailable,
            best_unit: None,
        }
    }

    fn artifact(cell_count: usize, merge_mode: CoverageMergeMode) -> CoverageArtifact {
        CoverageArtifact {
            id: CoverageId("unset".to_string()),
            session_id: serde_json::from_value(serde_json::Value::String("s-1".to_string()))
                .unwrap(),
            cells: (0..cell_count)
                .map(|index| cell(47.0 + index as f64 * 1e-4, -122.0, 15.0, false))
                .collect(),
            resolution_m: 100.0,
            range_m: 8_000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: 0.0,
            merge_mode,
            node_ids: vec![1],
            created_unix: crate::timestamp::now_unix_seconds(),
            bounds: None,
            provenance: None,
        }
    }

    #[test]
    fn a_stored_result_comes_back_by_its_handle() {
        let store = CoverageStore::new();
        let id = store
            .store(artifact(10, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        let held = store.get(&id).unwrap();
        assert_eq!(held.cells.len(), 10);
        assert_eq!(held.id, id);
        assert_eq!(store.retained_cells(), 10);
    }

    #[test]
    fn an_unknown_handle_says_how_to_recover() {
        let store = CoverageStore::new();
        let error = store.get(&CoverageId("covmap-99".to_string())).unwrap_err();
        assert!(error.contains("list_coverage"), "{error}");
        assert!(error.contains("evicted"), "{error}");
    }

    #[test]
    fn handles_are_distinct_across_stores_of_the_same_shape() {
        let store = CoverageStore::new();
        let first = store
            .store(artifact(5, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        let second = store
            .store(artifact(5, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        assert_ne!(first, second);
        assert!(store.get(&first).is_ok());
        assert!(store.get(&second).is_ok());
    }

    #[test]
    fn listing_reports_newest_first() {
        let store = CoverageStore::new();
        let first = store
            .store(artifact(1, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        let second = store
            .store(artifact(1, CoverageMergeMode::BestUnit))
            .unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].coverage_id, second);
        assert_eq!(listed[1].coverage_id, first);
    }

    #[test]
    fn only_the_best_unit_family_carries_per_node_margins() {
        // The coverage-index analyses build an empty index without these, so a
        // caller has to be able to tell before spending minutes on one.
        for mode in [
            CoverageMergeMode::BestUnit,
            CoverageMergeMode::Redundancy,
            CoverageMergeMode::UniqueCoverage,
        ] {
            assert!(artifact(1, mode).has_node_margins(), "{mode:?}");
        }
        assert!(!artifact(1, CoverageMergeMode::MaxFadeMargin).has_node_margins());
    }

    #[test]
    fn margin_points_skip_cells_with_no_prediction() {
        let mut held = artifact(0, CoverageMergeMode::MaxFadeMargin);
        held.cells = vec![
            cell(47.1, -122.1, 18.0, false),
            cell(47.2, -122.2, 0.0, true),
            cell(47.3, -122.3, 4.0, false),
        ];
        let points = held.margin_points();
        assert_eq!(points.len(), 2, "an unavailable cell is not a measurement");
        assert!((points[0].0 - 47.1).abs() < 1e-9);
        assert!((points[0].2 - 18.0).abs() < 1e-6);
    }

    #[test]
    fn the_total_held_stays_within_the_cell_budget() {
        let store = CoverageStore::new();
        // Three runs of half the budget each: the first must be evicted.
        let half = MAX_RETAINED_CELLS / 2;
        let first = store
            .store(artifact(half, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        let second = store
            .store(artifact(half, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        let third = store
            .store(artifact(half, CoverageMergeMode::MaxFadeMargin))
            .unwrap();

        assert!(
            store.retained_cells() <= MAX_RETAINED_CELLS,
            "held {} cells",
            store.retained_cells()
        );
        // The newest is always kept; the oldest goes first.
        assert!(store.get(&third).is_ok());
        assert!(store.get(&first).is_err(), "the oldest should be evicted");
        assert!(store.get(&second).is_ok());
    }

    #[test]
    fn a_single_oversized_result_is_still_kept() {
        // A caller that just waited minutes for one run must get it back, even if
        // it alone exceeds the budget.
        let store = CoverageStore::new();
        let id = store
            .store(artifact(
                MAX_RETAINED_CELLS + 1_000,
                CoverageMergeMode::MaxFadeMargin,
            ))
            .unwrap();
        assert!(store.get(&id).is_ok());
    }

    #[test]
    fn dropping_a_result_frees_its_cells() {
        let store = CoverageStore::new();
        let id = store
            .store(artifact(100, CoverageMergeMode::MaxFadeMargin))
            .unwrap();
        assert!(store.drop_one(&id).unwrap());
        assert_eq!(store.retained_cells(), 0);
        assert!(store.get(&id).is_err());
        // Dropping twice is not an error, it just reports nothing was there.
        assert!(!store.drop_one(&id).unwrap());
    }

    #[test]
    fn a_summary_states_whether_the_result_can_drive_an_index() {
        let store = CoverageStore::new();
        store
            .store(artifact(3, CoverageMergeMode::BestUnit))
            .unwrap();
        let listed = store.list().unwrap();
        assert!(listed[0].has_node_margins);
        assert_eq!(listed[0].cell_count, 3);
        assert!(!listed[0].created_utc.is_empty());
    }
}
