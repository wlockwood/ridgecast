//! Per-node progress for the slow parts of a calculation.
//!
//! Coverage and link passes spend most of their time on a handful of nodes at a
//! time — downloading terrain, cropping LiDAR, then solving. Without a per-node
//! signal the map looks finished while several nodes are still empty, and there
//! is no way to tell a node with genuinely no coverage from one whose data has
//! not arrived. This tracks what each node is waiting on so the map can say so.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// What a node is currently waiting on.
///
/// These are deliberately finer-grained than "busy". A cold coverage run spends
/// most of its wall clock fetching, not solving, and folding that into
/// "Calculating" leaves the user watching a percentage crawl with no idea
/// whether the machine is working or the network is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeWorkStage {
    /// Queued behind other nodes; nothing has started for it yet.
    Queued,
    /// Validating local terrain and land-cover inputs for this node.
    CheckingLocalData,
    /// The node's planned terrain, land cover, or surface inputs are downloading.
    WaitingForData,
    /// Downloading the LiDAR tiles needed by this node's surface.
    FetchingLidar,
    /// Resolving the LiDAR catalog and cropping a DSM surface for this node.
    /// Separate from `Fetching` because it is the slowest cold-cache step by a
    /// wide margin and worth naming.
    Surface,
    /// Sampling terrain and land cover, downloading whatever tiles are missing.
    Fetching,
    /// Reading cached terrain and land cover into the next calculation batch.
    PreparingProfiles,
    /// Solving propagation over profiles already in hand.
    Solving,
}

impl NodeWorkStage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::CheckingLocalData => "Checking local data",
            Self::WaitingForData => "Waiting for downloads",
            Self::FetchingLidar => "Fetching LiDAR",
            Self::Surface => "Building surface",
            Self::Fetching => "Fetching terrain",
            Self::PreparingProfiles => "Preparing profiles",
            Self::Solving => "Calculating",
        }
    }

    /// What this node is waiting on, and whether that is the network or the
    /// machine — the distinction the labels alone cannot carry.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Queued => {
                "Waiting for a local-data check, surface preparation, or a calculation worker."
            }
            Self::CheckingLocalData => {
                "Checking terrain and land-cover inputs, including files already on disk."
            }
            Self::WaitingForData => {
                "Waiting for this node's planned terrain and land-cover downloads. Nodes whose inputs are ready can calculate while these downloads continue."
            }
            Self::FetchingLidar => {
                "Downloading the LiDAR tiles needed to build this node's surface. Network-bound."
            }
            Self::Surface => "Cropping this node's LiDAR data into a surface. CPU-bound.",
            Self::Fetching => {
                "Sampling elevation and land cover along this node's profiles, downloading any tiles that are missing."
            }
            Self::PreparingProfiles => {
                "Reading terrain and land cover into profiles for the next propagation batch."
            }
            Self::Solving => {
                "Running the propagation model over the profiles already in hand. CPU-bound."
            }
        }
    }
}

/// Which run put a node in the tracker.
///
/// Both passes share one tracker, and a coverage run can be superseded at any
/// moment by a selection change. Recording the owner is what lets a superseded
/// run's badges be retired without touching the other pass's — see
/// [`NodeWorkTracker::retire_superseded_coverage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkSource {
    /// The link/path calculation, which has one run at a time.
    Links,
    /// One coverage generation, identified by the version it was started with.
    Coverage(u64),
}

#[derive(Clone, Debug)]
struct NodeWork {
    source: WorkSource,
    stage: NodeWorkStage,
    /// When this activity began, for the rate estimate. `None` while the node
    /// is only queued, so waiting in line does not distort its ETA.
    started: Option<Instant>,
    /// When another pass displaced this report. Suspended time is excluded
    /// from the ETA when the report becomes visible again.
    suspended_at: Option<Instant>,
    fraction: f32,
}

/// Work reported by another pass for the same node.
///
/// Link and coverage calculations are independent, so either can report while
/// the other one is already busy. Keeping the displaced report means retiring
/// one pass reveals the other instead of making the node look finished until
/// its next progress tick happens to arrive.
#[derive(Clone, Debug)]
struct NodeWorkSlot {
    active: NodeWork,
    suspended: Vec<NodeWork>,
}

/// What the map needs to draw a node's progress.
#[derive(Clone, Copy, Debug)]
pub struct NodeWorkStatus {
    pub stage: NodeWorkStage,
    /// Completion in `0..=1`, or `None` when the stage cannot estimate one.
    pub fraction: Option<f32>,
    /// Estimated time remaining, once there is enough history to mean anything.
    pub eta: Option<Duration>,
}

/// Concurrent activities in one coverage generation, independent of link work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoverageWorkSummary {
    pub solving: usize,
    pub preparing: usize,
    pub waiting_for_data: usize,
    pub queued: usize,
}

impl CoverageWorkSummary {
    fn stage_count(&mut self, stage: NodeWorkStage) -> &mut usize {
        match stage {
            NodeWorkStage::Queued => &mut self.queued,
            NodeWorkStage::WaitingForData
            | NodeWorkStage::FetchingLidar
            | NodeWorkStage::Fetching => &mut self.waiting_for_data,
            NodeWorkStage::CheckingLocalData
            | NodeWorkStage::Surface
            | NodeWorkStage::PreparingProfiles => &mut self.preparing,
            NodeWorkStage::Solving => &mut self.solving,
        }
    }

    /// Names current work without calling data waits a propagation calculation.
    pub fn activity_text(self, engine: &str) -> Option<String> {
        let mut parts = Vec::new();
        if self.solving > 0 {
            parts.push(format!("Calculating ({engine})"));
        }
        if self.preparing > 0 {
            parts.push(if parts.is_empty() {
                "Preparing coverage".to_string()
            } else {
                format!("{} preparing", self.preparing)
            });
        }
        if self.waiting_for_data > 0 {
            parts.push(if parts.is_empty() {
                format!(
                    "Waiting for downloads ({} node{})",
                    self.waiting_for_data,
                    if self.waiting_for_data == 1 { "" } else { "s" }
                )
            } else {
                format!("{} waiting for downloads", self.waiting_for_data)
            });
        }
        if self.queued > 0 {
            parts.push(if parts.is_empty() {
                format!(
                    "Queued for calculation ({} node{})",
                    self.queued,
                    if self.queued == 1 { "" } else { "s" }
                )
            } else {
                format!("{} queued", self.queued)
            });
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

impl NodeWorkStatus {
    /// Compact readout for the badge: `Calculating  62% · ~14s`.
    ///
    /// Every number is padded to its widest form. The badge is centered under
    /// its node and drawn in a fixed-width font, so a string that changes
    /// width moves both of its ends every time the percentage ticks over —
    /// which reads as the badge jittering rather than as progress.
    pub fn badge_text(&self) -> String {
        let mut text = self.stage.label().to_string();
        if let Some(fraction) = self.fraction {
            text.push_str(&format!(" {:>3.0}%", (fraction * 100.0).clamp(0.0, 100.0)));
        }
        if let Some(eta) = self.eta {
            text.push_str(&format!(" · ~{}", format_eta_padded(eta)));
        }
        text
    }
}

/// Renders a remaining time at a precision the estimate can actually support.
///
/// Shared with the whole-run step tracker so both readouts round the same way.
pub(crate) fn format_eta(eta: Duration) -> String {
    format_eta_to_width(eta, 1)
}

/// [`format_eta`] with the leading number padded to two digits, for readouts
/// that must not change width as the estimate counts down.
pub(crate) fn format_eta_padded(eta: Duration) -> String {
    let seconds = eta.as_secs();
    if seconds >= 3600 {
        format!("{:>2}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    } else {
        // Keep the minute field even below one minute. `59s` turning into
        // ` 1m00s` was a three-character jump in a badge centered under a
        // node, which looked like the map was twitching just as an estimate
        // became useful.
        format!("{:>2}m{:02}s", seconds / 60, seconds % 60)
    }
}

/// Picks hours+minutes, minutes+seconds, or seconds by magnitude; sub-second values show as `1s`
/// so a live estimate never reads `0s`.
fn format_eta_to_width(eta: Duration, lead_width: usize) -> String {
    let seconds = eta.as_secs();
    let (lead, rest) = if seconds >= 3600 {
        (seconds / 3600, format!("h{:02}m", (seconds % 3600) / 60))
    } else if seconds >= 60 {
        (seconds / 60, format!("m{:02}s", seconds % 60))
    } else {
        (seconds.max(1), "s".to_string())
    };
    format!("{lead:>lead_width$}{rest}")
}

/// Which nodes are mid-calculation, and how far along.
#[derive(Default)]
pub struct NodeWorkTracker {
    nodes: HashMap<crate::graph::models::NodeId, NodeWorkSlot>,
    coverage: HashMap<u64, CoverageWork>,
}

#[derive(Default)]
struct CoverageWork {
    stages: BTreeMap<crate::graph::models::NodeId, NodeWorkStage>,
    summary: CoverageWorkSummary,
}

impl CoverageWork {
    fn record(&mut self, id: crate::graph::models::NodeId, stage: NodeWorkStage) {
        if self.stages.get(&id) == Some(&stage) {
            return;
        }
        if let Some(previous) = self.stages.insert(id, stage) {
            *self.summary.stage_count(previous) -= 1;
        }
        *self.summary.stage_count(stage) += 1;
    }

    fn remove(&mut self, id: crate::graph::models::NodeId) {
        if let Some(stage) = self.stages.remove(&id) {
            *self.summary.stage_count(stage) -= 1;
        }
    }
}

/// Below this, an ETA is guesswork: a node that has just started has no rate to
/// extrapolate from, and showing one that swings wildly is worse than none.
const MIN_ELAPSED_FOR_ETA: Duration = Duration::from_millis(1500);
/// Likewise, under 2% done the elapsed-to-fraction ratio is too noisy to extrapolate from.
const MIN_FRACTION_FOR_ETA: f32 = 0.02;

impl NodeWorkTracker {
    /// Whether any pass still has node work to report.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Marks every listed node as waiting its turn, discarding any earlier run.
    #[cfg(test)]
    pub fn queue_all<I>(&mut self, ids: I)
    where
        I: IntoIterator<Item = crate::graph::models::NodeId>,
    {
        self.nodes.clear();
        self.coverage.clear();
        for id in ids {
            self.nodes.insert(
                id,
                NodeWorkSlot {
                    active: NodeWork {
                        source: WorkSource::Links,
                        stage: NodeWorkStage::Queued,
                        started: None,
                        suspended_at: None,
                        fraction: 0.0,
                    },
                    suspended: Vec::new(),
                },
            );
        }
    }

    /// Reports the node's current activity. Each activity has its own fraction
    /// and clock: a download rate cannot estimate the subsequent CPU work.
    ///
    /// `source` is the run making the claim. If the other pass is already
    /// working on this node, its latest report remains suspended and becomes
    /// visible again if this pass finishes first.
    pub fn begin(
        &mut self,
        id: crate::graph::models::NodeId,
        source: WorkSource,
        stage: NodeWorkStage,
    ) {
        let mut stage_changed = false;
        let slot = self.nodes.entry(id).or_insert_with(|| {
            stage_changed = true;
            NodeWorkSlot {
                active: NodeWork {
                    source,
                    stage,
                    started: None,
                    suspended_at: None,
                    fraction: 0.0,
                },
                suspended: Vec::new(),
            }
        });
        if slot.active.source != source {
            let now = Instant::now();
            // Resume this pass's prior report when it is available. A link
            // fetch can be interrupted by coverage and then report again
            // before either completes; replacing its earlier state would make
            // its ETA needlessly restart.
            let mut active = slot
                .suspended
                .iter()
                .position(|work| work.source == source)
                .map(|index| slot.suspended.remove(index))
                .unwrap_or(NodeWork {
                    source,
                    stage,
                    started: None,
                    suspended_at: None,
                    fraction: 0.0,
                });
            if let Some(suspended_at) = active.suspended_at.take()
                && let Some(started) = active.started
            {
                active.started = started.checked_add(now.duration_since(suspended_at));
            }
            let mut displaced = std::mem::replace(&mut slot.active, active);
            displaced.suspended_at = Some(now);
            slot.suspended.push(displaced);
            stage_changed = true;
        }
        if slot.active.stage != stage {
            stage_changed = true;
            slot.active.stage = stage;
            slot.active.fraction = 0.0;
            slot.active.started = (stage != NodeWorkStage::Queued).then(Instant::now);
        }
        if slot.active.started.is_none() && stage != NodeWorkStage::Queued {
            slot.active.started = Some(Instant::now());
        }
        if stage_changed && let WorkSource::Coverage(version) = source {
            self.coverage.entry(version).or_default().record(id, stage);
        }
    }

    /// Drops every badge raised by a coverage run other than `current`.
    ///
    /// This is the guarantee that a coverage badge cannot outlive its run.
    /// A canceled worker cannot be relied on to retire its own badges: it
    /// bails out of a dozen different places (mid-chunk, mid-ray, mid-assembly)
    /// and any of them would otherwise leave a node frozen at whatever
    /// percentage it had reached, forever. Superseding a coverage run happens
    /// in exactly one place — the version bump in `begin_coverage_run` — so
    /// retiring the old run's badges there covers every way a run can end.
    pub fn retire_superseded_coverage(&mut self, current: u64) {
        if self.coverage.keys().all(|&version| version == current) {
            return;
        }
        self.coverage.retain(|&version, _| version == current);
        self.remove_matching(
            |source| matches!(source, WorkSource::Coverage(version) if version != current),
        );
    }

    /// Drops every badge raised by the link pass, leaving coverage alone.
    ///
    /// The link pass never reports its nodes finished one at a time, so the
    /// end of the run is the only thing that retires them.
    pub fn retire_links(&mut self) {
        self.remove_matching(|source| source == WorkSource::Links);
    }

    /// Reports how far through its own work a node is.
    ///
    /// A report of exactly zero restarts the node rather than being swallowed.
    /// A run reports progress from more than one place — the pre-flight that
    /// fetches every node's ground, then the per-node loop that solves it —
    /// and those measure different things. Without a restart the pre-flight's
    /// final 1.0 outlived it: the solve's own reports were all smaller, the
    /// maximum below discarded every one of them, and the node sat at 100%
    /// through work that had barely started. At a fraction of 1.0 the estimate
    /// also collapses to nothing, which is where the stuck `100% · ~1s` badge
    /// came from.
    pub fn advance(&mut self, id: crate::graph::models::NodeId, fraction: f32) {
        if let Some(slot) = self.nodes.get_mut(&id) {
            let entry = &mut slot.active;
            let fraction = fraction.clamp(0.0, 1.0);
            if fraction == 0.0 {
                entry.fraction = 0.0;
                entry.started = Some(Instant::now());
                return;
            }
            // Otherwise never let a report move backwards: the bar jittering
            // undermines the estimate it is supposed to support.
            entry.fraction = entry.fraction.max(fraction);
        }
    }

    /// Retires one node's badge on behalf of `source`.
    ///
    /// A node the other pass has claimed in the meantime belongs to that pass,
    /// and its badge is that pass's to retire — the two run at the same time
    /// and share this tracker.
    pub fn finish(&mut self, id: crate::graph::models::NodeId, source: WorkSource) {
        if let WorkSource::Coverage(version) = source
            && let Some(coverage) = self.coverage.get_mut(&version)
        {
            coverage.remove(id);
        }
        self.remove_matching_from(id, |candidate| candidate == source);
    }

    /// The displayed (active) report for a node, or `None` if it has no tracked work.
    pub fn status(&self, id: &crate::graph::models::NodeId) -> Option<NodeWorkStatus> {
        self.nodes
            .get(id)
            .map(|slot| Self::work_status(&slot.active))
    }

    fn work_status(work: &NodeWork) -> NodeWorkStatus {
        let fraction = match work.stage {
            NodeWorkStage::Queued | NodeWorkStage::CheckingLocalData => None,
            _ => Some(work.fraction),
        };
        let eta = work.started.and_then(|started| {
            let elapsed = started.elapsed();
            if elapsed < MIN_ELAPSED_FOR_ETA || work.fraction < MIN_FRACTION_FOR_ETA {
                return None;
            }
            // A stage that has reported everything it has to report is waiting
            // on whatever comes next, and how long that takes is not something
            // its own rate can predict. Extrapolating anyway produces the
            // "100% · ~1s" that sits there for minutes and reads as a hang.
            if work.fraction >= 1.0 {
                return None;
            }
            let total = elapsed.as_secs_f64() / work.fraction as f64;
            Duration::try_from_secs_f64((total - elapsed.as_secs_f64()).max(0.0)).ok()
        });
        NodeWorkStatus {
            stage: work.stage,
            fraction,
            eta,
        }
    }

    /// Returns a list of all active nodes and their current status.
    #[cfg(test)]
    pub fn snapshot(&self) -> Vec<(crate::graph::models::NodeId, NodeWorkStatus)> {
        self.nodes
            .keys()
            .filter_map(|id| self.status(id).map(|s| (*id, s)))
            .collect()
    }

    /// Includes coverage reports displaced by concurrent link reports.
    pub fn coverage_summary(&self, version: u64) -> CoverageWorkSummary {
        self.coverage
            .get(&version)
            .map_or_else(CoverageWorkSummary::default, |work| work.summary)
    }

    /// Coverage rows retain this generation's own report during link activity.
    pub fn coverage_rows(
        &self,
        version: u64,
        first: crate::graph::models::NodeId,
    ) -> impl Iterator<Item = (crate::graph::models::NodeId, NodeWorkStatus)> {
        let source = WorkSource::Coverage(version);
        self.coverage
            .get(&version)
            .into_iter()
            .flat_map(move |coverage| {
                coverage.stages.range(first..).filter_map(move |(&id, _)| {
                    let slot = self.nodes.get(&id)?;
                    std::iter::once(&slot.active)
                        .chain(&slot.suspended)
                        .find(|work| work.source == source)
                        .map(|work| (id, Self::work_status(work)))
                })
            })
    }

    pub fn previous_coverage_page(
        &self,
        version: u64,
        first: crate::graph::models::NodeId,
        page_size: usize,
    ) -> Option<crate::graph::models::NodeId> {
        let coverage = self.coverage.get(&version)?;
        coverage
            .stages
            .range(..first)
            .rev()
            .take(page_size)
            .last()
            .map(|(&id, _)| id)
    }

    /// Removes matching reports whether they are currently displayed or
    /// waiting behind another pass. If the displayed report is removed, the
    /// most recently suspended remaining report becomes visible immediately.
    fn remove_matching(&mut self, matches: impl Fn(WorkSource) -> bool + Copy) {
        let ids: Vec<_> = self.nodes.keys().copied().collect();
        for id in ids {
            self.remove_matching_from(id, matches);
        }
    }

    fn remove_matching_from(
        &mut self,
        id: crate::graph::models::NodeId,
        matches: impl Fn(WorkSource) -> bool,
    ) {
        let Some(mut slot) = self.nodes.remove(&id) else {
            return;
        };
        slot.suspended.retain(|work| !matches(work.source));
        if matches(slot.active.source) {
            if let Some(next) = slot.suspended.pop() {
                slot.active = next;
            } else {
                return;
            }
        }
        self.nodes.insert(id, slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_node_reports_no_progress_and_no_estimate() {
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1, 2]);
        let status = tracker.status(&1).expect("queued nodes are tracked");
        assert_eq!(status.stage, NodeWorkStage::Queued);
        assert_eq!(status.fraction, None);
        assert_eq!(status.eta, None);
        assert_eq!(status.badge_text(), "Queued");
    }

    #[test]
    fn lidar_downloads_and_surface_building_have_distinct_badges() {
        assert_eq!(NodeWorkStage::FetchingLidar.label(), "Fetching LiDAR");
        assert_eq!(NodeWorkStage::Surface.label(), "Building surface");
    }

    #[test]
    fn a_new_profile_batch_reports_fetching_after_solving() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Solving);
        tracker.advance(1, 0.8);
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Fetching);
        tracker.advance(1, 0.2);
        let status = tracker.status(&1).unwrap();
        assert_eq!(status.stage, NodeWorkStage::Fetching);
        assert_eq!(status.fraction, Some(0.2));
    }

    #[test]
    fn an_untracked_node_has_no_status_at_all() {
        let tracker = NodeWorkTracker::default();
        assert!(tracker.status(&999).is_none());
        assert!(tracker.is_empty());
    }

    #[test]
    fn finishing_a_node_stops_it_being_drawn_as_busy() {
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1]);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        assert!(tracker.status(&1).is_some());
        tracker.finish(1, WorkSource::Links);
        assert!(tracker.status(&1).is_none());
        assert!(tracker.is_empty());
    }

    #[test]
    fn a_finished_run_leaves_nothing_drawn_on_the_map() {
        // The link pass never reports nodes finished one by one, so the only
        // thing that retires its badges is the end of the run. Without that,
        // every node kept "Fetching terrain 100%" beside links that had already
        // been drawn, for the rest of the session.
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1, 2, 3]);
        for id in [1, 2, 3] {
            tracker.begin(id, WorkSource::Links, NodeWorkStage::Fetching);
            tracker.advance(id, 1.0);
        }
        assert!(!tracker.is_empty());
        tracker.retire_links();
        assert!(tracker.is_empty());
        assert!(tracker.status(&1).is_none());
    }

    #[test]
    fn the_solve_is_not_stuck_at_the_prefetch_final_reading() {
        // The pre-flight finishes every node's ground at 1.0, then the solve
        // starts reporting its own, much smaller, progress. Taking the maximum
        // of the two pinned the node at 100% for the whole solve, and a
        // fraction of 1.0 makes the estimate collapse to the "~1s" floor.
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1]);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Surface);
        tracker.advance(1, 1.0);
        assert_eq!(tracker.status(&1).expect("tracked").fraction, Some(1.0));

        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        tracker.advance(1, 0.0);
        let status = tracker.status(&1).expect("tracked");
        assert_eq!(status.fraction, Some(0.0), "the solve inherited 100%");
        assert!(status.eta.is_none(), "an estimate survived the restart");

        tracker.advance(1, 0.25);
        assert_eq!(tracker.status(&1).expect("tracked").fraction, Some(0.25));
    }

    #[test]
    fn progress_never_moves_backwards() {
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1]);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        tracker.advance(1, 0.6);
        tracker.advance(1, 0.2);
        let status = tracker.status(&1).expect("tracked");
        assert_eq!(status.fraction, Some(0.6));
    }

    #[test]
    fn an_estimate_waits_until_it_would_mean_something() {
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1]);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        tracker.advance(1, 0.5);
        // Barely started: extrapolating from a few milliseconds would produce a
        // number that swings by minutes between frames.
        assert_eq!(tracker.status(&1).unwrap().eta, None);

        // Enough elapsed, but no measurable progress to divide by.
        let mut tracker = NodeWorkTracker::default();
        tracker.nodes.insert(
            1,
            NodeWorkSlot {
                active: NodeWork {
                    source: WorkSource::Links,
                    stage: NodeWorkStage::Solving,
                    started: Some(Instant::now() - Duration::from_secs(30)),
                    suspended_at: None,
                    fraction: 0.0,
                },
                suspended: Vec::new(),
            },
        );
        assert_eq!(tracker.status(&1).unwrap().eta, None);
    }

    #[test]
    fn an_estimate_extrapolates_from_the_rate_so_far() {
        let mut tracker = NodeWorkTracker::default();
        tracker.nodes.insert(
            1,
            NodeWorkSlot {
                active: NodeWork {
                    source: WorkSource::Links,
                    stage: NodeWorkStage::Solving,
                    started: Some(Instant::now() - Duration::from_secs(10)),
                    suspended_at: None,
                    fraction: 0.25,
                },
                suspended: Vec::new(),
            },
        );
        let eta = tracker.status(&1).unwrap().eta.expect("an estimate");
        // A quarter done in ten seconds implies about thirty seconds left.
        assert!(
            (28..=32).contains(&eta.as_secs()),
            "estimated {}s remaining",
            eta.as_secs()
        );
    }

    #[test]
    fn changing_activity_restarts_its_rate_estimate() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Fetching);
        tracker.nodes.get_mut(&1).unwrap().active.started =
            Some(Instant::now() - Duration::from_secs(30));
        tracker.advance(1, 0.5);
        assert!(tracker.status(&1).unwrap().eta.is_some());
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        let status = tracker.status(&1).unwrap();
        assert_eq!(status.stage, NodeWorkStage::Solving);
        assert_eq!(status.fraction, Some(0.0));
        assert_eq!(status.eta, None, "the solve inherited the download rate");
    }

    #[test]
    fn the_badge_says_what_is_happening_and_for_how_much_longer() {
        let mut tracker = NodeWorkTracker::default();
        tracker.nodes.insert(
            1,
            NodeWorkSlot {
                active: NodeWork {
                    source: WorkSource::Links,
                    stage: NodeWorkStage::Fetching,
                    started: Some(Instant::now() - Duration::from_secs(10)),
                    suspended_at: None,
                    fraction: 0.5,
                },
                suspended: Vec::new(),
            },
        );
        assert_eq!(
            tracker.status(&1).unwrap().badge_text(),
            "Fetching terrain  50% · ~ 0m10s"
        );
    }

    /// The badge is centered under its node, so any change in width moves the
    /// text. Padding both numbers is what stops it twitching sideways once a
    /// second for the length of a run.
    #[test]
    fn the_badge_keeps_its_width_as_the_numbers_change() {
        let widths: std::collections::HashSet<usize> =
            [(0.05, 9), (0.5, 45), (1.0, 59), (0.07, 5), (0.99, 12)]
                .into_iter()
                .map(|(fraction, seconds)| {
                    NodeWorkStatus {
                        stage: NodeWorkStage::Solving,
                        fraction: Some(fraction),
                        eta: Some(Duration::from_secs(seconds)),
                    }
                    .badge_text()
                    .chars()
                    .count()
                })
                .collect();
        assert_eq!(widths.len(), 1, "badge width varies: {widths:?}");
    }

    /// The LiDAR fetch covers a whole run at once, so it ends with every node
    /// it spoke for at 100%. Extrapolating an estimate from that gives "~1s",
    /// and a map full of nodes reading `100% · ~1s` while a long solve runs is
    /// indistinguishable from a map full of nodes that have hung.
    #[test]
    fn a_stage_that_has_finished_stops_predicting_the_next_one() {
        let mut tracker = NodeWorkTracker::default();
        tracker.nodes.insert(
            1,
            NodeWorkSlot {
                active: NodeWork {
                    source: WorkSource::Coverage(1),
                    stage: NodeWorkStage::FetchingLidar,
                    started: Some(Instant::now() - Duration::from_secs(10)),
                    suspended_at: None,
                    fraction: 1.0,
                },
                suspended: Vec::new(),
            },
        );
        let status = tracker.status(&1).expect("tracked");
        assert_eq!(status.eta, None, "a completed stage still counted down");
        assert_eq!(status.badge_text(), "Fetching LiDAR 100%");
    }

    /// A node waiting its turn says so, with no number to look stuck at. This
    /// is what the shared LiDAR fetch hands its nodes back to once it is done.
    #[test]
    fn a_node_handed_back_to_the_queue_shows_no_number() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(4), NodeWorkStage::FetchingLidar);
        tracker.advance(1, 1.0);
        tracker.begin(1, WorkSource::Coverage(4), NodeWorkStage::Queued);
        tracker.advance(1, 0.0);
        let status = tracker.status(&1).expect("tracked");
        assert_eq!(status.fraction, None);
        assert_eq!(status.eta, None);
        assert_eq!(status.badge_text(), "Queued");
    }

    /// The two passes overlap, so neither may retire a node the other has
    /// taken over — a coverage run claiming a node mid-link-run would
    /// otherwise lose its badge the moment the link pass tidied up.
    #[test]
    fn a_pass_cannot_retire_a_node_the_other_one_owns() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(2), NodeWorkStage::Solving);
        tracker.finish(1, WorkSource::Links);
        assert!(
            tracker.status(&1).is_some(),
            "the link pass retired a coverage badge"
        );
        tracker.finish(1, WorkSource::Coverage(2));
        assert!(
            tracker.status(&1).is_none(),
            "the owner could not retire it"
        );
    }

    /// A canceled coverage worker gives up wherever it happens to be and
    /// never retires its own badges. Superseding the run has to do it, or the
    /// map keeps a frozen percentage under every node that was mid-flight —
    /// which is what deselecting a few nodes used to leave behind.
    #[test]
    fn superseding_a_coverage_run_retires_the_badges_it_left_behind() {
        let mut tracker = NodeWorkTracker::default();
        for id in [1, 2, 3] {
            tracker.begin(id, WorkSource::Coverage(7), NodeWorkStage::Solving);
            tracker.advance(id, 0.42);
        }
        tracker.retire_superseded_coverage(7);
        assert_eq!(
            tracker.snapshot().len(),
            3,
            "the run that is still current lost its own badges"
        );

        tracker.retire_superseded_coverage(8);
        assert!(
            tracker.is_empty(),
            "a superseded run's badges outlived it: {:?}",
            tracker.snapshot()
        );
    }

    /// The two passes share one tracker, so retiring either one's badges must
    /// leave the other's alone. Clearing the whole tracker at the end of a
    /// link run is what used to wipe a coverage run that was still going.
    #[test]
    fn retiring_one_pass_leaves_the_other_pass_alone() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Fetching);
        tracker.begin(2, WorkSource::Coverage(3), NodeWorkStage::Solving);

        tracker.retire_links();
        assert!(tracker.status(&1).is_none(), "the link badge survived");
        assert!(tracker.status(&2).is_some(), "coverage lost its badge");

        tracker.begin(1, WorkSource::Coverage(3), NodeWorkStage::Solving);
        tracker.retire_links();
        assert!(
            tracker.status(&1).is_some(),
            "coverage took the node over, so the link pass must not retire it"
        );
    }

    /// Every stage has to name a distinguishable activity. "Processing" for
    /// both the download and the solve is what left the user unable to tell
    /// whether the machine or the network was the holdup.
    #[test]
    fn every_stage_names_a_distinct_activity() {
        let labels = [
            NodeWorkStage::Queued,
            NodeWorkStage::CheckingLocalData,
            NodeWorkStage::WaitingForData,
            NodeWorkStage::FetchingLidar,
            NodeWorkStage::Surface,
            NodeWorkStage::Fetching,
            NodeWorkStage::PreparingProfiles,
            NodeWorkStage::Solving,
        ]
        .map(NodeWorkStage::label);
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(
            unique.len(),
            labels.len(),
            "stage labels collide: {labels:?}"
        );
    }

    #[test]
    fn estimates_are_rendered_at_a_readable_precision() {
        assert_eq!(format_eta(Duration::from_millis(200)), "1s");
        assert_eq!(format_eta(Duration::from_secs(45)), "45s");
        assert_eq!(format_eta(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_eta(Duration::from_secs(3725)), "1h02m");
    }

    #[test]
    fn padded_estimates_keep_a_badge_the_same_width_across_a_minute_boundary() {
        assert_eq!(format_eta_padded(Duration::from_secs(9)), " 0m09s");
        assert_eq!(format_eta_padded(Duration::from_secs(45)), " 0m45s");
        assert_eq!(format_eta_padded(Duration::from_secs(90)), " 1m30s");
        assert_eq!(format_eta_padded(Duration::from_secs(3725)), " 1h02m");
        assert_eq!(
            format_eta_padded(Duration::from_secs(59)).len(),
            format_eta_padded(Duration::from_secs(60)).len(),
            "a one-minute rollover must not move a centered badge"
        );
    }

    #[test]
    fn finishing_one_overlapping_pass_restores_the_other_badge() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Fetching);
        tracker.advance(1, 0.4);
        tracker.begin(1, WorkSource::Coverage(9), NodeWorkStage::Solving);
        tracker.advance(1, 0.6);

        tracker.finish(1, WorkSource::Coverage(9));
        let status = tracker.status(&1).expect("the link work is still active");
        assert_eq!(status.stage, NodeWorkStage::Fetching);
        assert_eq!(status.fraction, Some(0.4));

        tracker.finish(1, WorkSource::Links);
        assert!(tracker.status(&1).is_none());
    }

    #[test]
    fn a_new_run_forgets_the_previous_one() {
        let mut tracker = NodeWorkTracker::default();
        tracker.queue_all([1, 2]);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Solving);
        tracker.queue_all([3]);
        assert!(tracker.status(&1).is_none());
        assert_eq!(tracker.status(&3).unwrap().stage, NodeWorkStage::Queued);
    }

    #[test]
    fn later_profile_batches_can_return_to_preparation() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Surface);
        assert_eq!(tracker.status(&1).unwrap().stage, NodeWorkStage::Surface);

        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Solving);
        assert_eq!(tracker.status(&1).unwrap().stage, NodeWorkStage::Solving);

        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::PreparingProfiles);
        assert_eq!(
            tracker.status(&1).unwrap().stage,
            NodeWorkStage::PreparingProfiles
        );

        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Surface);
        assert_eq!(tracker.status(&1).unwrap().stage, NodeWorkStage::Surface);
    }

    #[test]
    fn coverage_summary_includes_displaced_reports_without_counting_link_work() {
        let mut tracker = NodeWorkTracker::default();
        let source = WorkSource::Coverage(4);
        tracker.begin(1, source, NodeWorkStage::Solving);
        tracker.begin(1, WorkSource::Links, NodeWorkStage::Fetching);
        tracker.begin(2, source, NodeWorkStage::PreparingProfiles);
        tracker.begin(3, source, NodeWorkStage::Surface);
        tracker.begin(4, source, NodeWorkStage::WaitingForData);
        tracker.begin(5, source, NodeWorkStage::FetchingLidar);
        tracker.begin(6, source, NodeWorkStage::Fetching);
        tracker.begin(7, source, NodeWorkStage::Queued);
        tracker.begin(8, WorkSource::Links, NodeWorkStage::Solving);
        tracker.begin(9, WorkSource::Coverage(3), NodeWorkStage::Solving);

        assert_eq!(
            tracker.coverage_summary(4),
            CoverageWorkSummary {
                solving: 1,
                preparing: 2,
                waiting_for_data: 3,
                queued: 1,
            }
        );
        let mut rows: Vec<_> = tracker.coverage_rows(4, 0).collect();
        rows.sort_by_key(|(id, _)| *id);
        assert_eq!(
            rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(rows[0].1.stage, NodeWorkStage::Solving);
    }

    #[test]
    fn coverage_reports_calculation_while_other_nodes_wait_for_data() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Solving);
        for id in [2, 3, 4] {
            tracker.begin(id, WorkSource::Coverage(1), NodeWorkStage::WaitingForData);
        }
        assert_eq!(
            tracker.coverage_summary(1).activity_text("CPU").as_deref(),
            Some("Calculating (CPU) · 3 waiting for downloads")
        );
    }

    #[test]
    fn a_data_wait_never_claims_the_calculation_engine_is_running() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::WaitingForData);
        tracker.begin(2, WorkSource::Links, NodeWorkStage::Solving);
        assert_eq!(
            tracker.coverage_summary(1).activity_text("GPU").as_deref(),
            Some("Waiting for downloads (1 node)")
        );
    }

    #[test]
    fn preparing_nodes_and_download_waits_remain_distinguishable() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::PreparingProfiles);
        tracker.begin(2, WorkSource::Coverage(1), NodeWorkStage::WaitingForData);
        tracker.begin(3, WorkSource::Coverage(1), NodeWorkStage::Queued);
        assert_eq!(
            tracker.coverage_summary(1).activity_text("CPU").as_deref(),
            Some("Preparing coverage · 1 waiting for downloads · 1 queued")
        );
    }

    #[test]
    fn a_ready_node_names_its_worker_queue_and_a_finished_run_has_no_activity() {
        let mut tracker = NodeWorkTracker::default();
        tracker.begin(1, WorkSource::Coverage(1), NodeWorkStage::Queued);
        assert_eq!(
            tracker.coverage_summary(1).activity_text("CPU").as_deref(),
            Some("Queued for calculation (1 node)")
        );
        tracker.finish(1, WorkSource::Coverage(1));
        assert_eq!(tracker.coverage_summary(1).activity_text("CPU"), None);
    }
}
