//! Whole-run progress for the activities a calculation performs.
//!
//! A single percentage cannot say what a run is doing. A cold coverage run
//! can spend minutes downloading inputs, and a bar
//! that sits at 0% through all of it is indistinguishable from a hung one.
//! [`NodeWorkTracker`](crate::node_work::NodeWorkTracker) answers this per
//! node; this answers it for the run as a whole, so the dialog can show which
//! activities are live and how much of each is left.
//!
//! Coverage downloads inputs while ready nodes build surfaces, sample terrain,
//! and solve. Several activities can run together. Each step therefore
//! keeps its own counter rather than inheriting completion from a later one.

use std::time::{Duration, Instant};

/// One step of a link or coverage run.
///
/// Both runs share [`CalcPhase::FetchingLidar`]; everything else is named for
/// the pipeline it belongs to, because "solving" means pairs on one side and
/// nodes on the other and a shared label would mislead in both directions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CalcPhase {
    /// Preparing the known coverage footprint's terrain and land-cover tiles.
    FetchingTerrain,
    /// Sampling each receiver's ambient noise floor, which can pull NLCD tiles.
    NoiseFloors,
    /// Pruning pairs that cannot close, then planning the LiDAR they need.
    PlanningLinks,
    /// Planning the LiDAR every node's coverage area needs.
    PlanningSurfaces,
    /// Downloading the whole run's missing LiDAR tiles as one phase.
    FetchingLidar,
    /// Cropping a bounded DSM blob per node from the fetched tiles.
    BuildingSurfaces,
    /// Sampling elevation and land cover along each node's profiles.
    SamplingTerrain,
    /// Building terrain and clutter profiles for queued network links.
    PreparingLinkProfiles,
    /// Running the propagation model over the queued link profiles.
    SolvingLinks,
    /// Running the propagation model over each node's sampled profiles.
    SolvingCoverage,
    /// Turning the solved grid into drawable cells.
    AssemblingMap,
}

impl CalcPhase {
    /// Full name, shown under its segment when there is room for it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::FetchingTerrain => "Preparing terrain",
            Self::NoiseFloors => "Noise floors",
            Self::PlanningLinks => "Planning paths",
            Self::PlanningSurfaces => "Planning LiDAR",
            Self::FetchingLidar => "Fetching LiDAR",
            Self::BuildingSurfaces => "Building surfaces",
            Self::SamplingTerrain => "Sampling terrain",
            Self::PreparingLinkProfiles => "Preparing profiles",
            Self::SolvingLinks => "Solving links",
            Self::SolvingCoverage => "Solving coverage",
            Self::AssemblingMap => "Assembling map",
        }
    }

    /// What this step's counter counts, for the "142 of 380 tiles" readout.
    pub const fn unit(self) -> &'static str {
        match self {
            Self::FetchingTerrain => "tiles",
            Self::NoiseFloors => "receivers",
            Self::PlanningLinks => "sites",
            Self::PlanningSurfaces => "sites",
            Self::FetchingLidar => "tiles",
            Self::BuildingSurfaces => "surfaces",
            Self::SamplingTerrain | Self::SolvingCoverage => "nodes",
            Self::PreparingLinkProfiles | Self::SolvingLinks => "pairs",
            Self::AssemblingMap => "cells",
        }
    }

    /// Why the step exists and what makes it slow, for the segment's tooltip.
    pub const fn description(self) -> &'static str {
        match self {
            Self::FetchingTerrain => {
                "Checking terrain and land-cover files for the selected nodes and fetching missing tiles. Ready nodes calculate while other inputs are prepared."
            }
            Self::NoiseFloors => {
                "Sampling the land cover around each receiver to model its noise floor. Downloads NLCD tiles that are not cached yet."
            }
            Self::PlanningLinks => {
                "Discarding pairs that cannot close even over open ground, then working out which LiDAR tiles the survivors need."
            }
            Self::PlanningSurfaces => {
                "Working out which LiDAR tiles every node's coverage area needs, before any of them are fetched."
            }
            Self::FetchingLidar => {
                "Downloading the whole run's missing LiDAR tiles in one pass. This is usually the slowest step on a cold cache, and is network-bound rather than CPU-bound."
            }
            Self::BuildingSurfaces => {
                "Cropping a bounded surface model around each coverage area or link corridor from the fetched tiles. Runs even when every tile is already cached."
            }
            Self::SamplingTerrain => {
                "Reading elevation and land cover along each profile. Downloads any terrain tiles that are still missing."
            }
            Self::PreparingLinkProfiles => {
                "Reading terrain and land cover, then composing LiDAR clutter along each link path before it can be solved."
            }
            Self::SolvingLinks => {
                "Running the propagation model over each queued link profile. CPU-bound and spread across all cores."
            }
            Self::SolvingCoverage => {
                "Running the propagation model over each node's profiles. CPU-bound and spread across all cores."
            }
            Self::AssemblingMap => {
                "Turning the solved grid into drawable cells and handing them to the map."
            }
        }
    }
}

/// How a step ended, once it has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Done,
    /// Nothing to do — every tile was already cached, or the step did not apply
    /// to this run. Worth distinguishing from `Done`: a fetch that never had to
    /// run is why a cold-looking run finished quickly.
    Skipped,
}

/// What a worker reports about one step.
#[derive(Clone, Copy, Debug)]
pub struct PhaseUpdate {
    pub phase: CalcPhase,
    done: u64,
    total: u64,
    outcome: Option<Outcome>,
}

impl PhaseUpdate {
    /// The step is running, `done` of `total` units through.
    pub fn counted(phase: CalcPhase, done: usize, total: usize) -> Self {
        Self {
            phase,
            done: done as u64,
            total: total as u64,
            outcome: None,
        }
    }

    /// The step is running but cannot say how far along it is.
    pub fn started(phase: CalcPhase) -> Self {
        Self {
            phase,
            done: 0,
            total: 0,
            outcome: None,
        }
    }

    /// The step is over, however far its counter got.
    pub fn finished(phase: CalcPhase) -> Self {
        Self {
            phase,
            done: 0,
            total: 0,
            outcome: Some(Outcome::Done),
        }
    }

    /// The step had no work to do.
    pub fn skipped(phase: CalcPhase) -> Self {
        Self {
            phase,
            done: 0,
            total: 0,
            outcome: Some(Outcome::Skipped),
        }
    }

    /// True if this update marks the step as skipped.
    pub fn is_skipped(self) -> bool {
        matches!(self.outcome, Some(Outcome::Skipped))
    }

    /// Notes this update in a task's performance record, keyed by the phase's `Debug` name.
    pub(crate) fn record(&self, record: &mut crate::perf_log::TaskRecord) {
        let phase = format!("{:?}", self.phase);
        match self.outcome {
            Some(Outcome::Done) => record.phase_done(&phase),
            Some(Outcome::Skipped) => record.phase_skipped(&phase),
            None => record.phase_running(&phase),
        }
    }
}

/// Lifecycle of a step as the UI shows it, derived from its counter and outcome.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PhaseState {
    /// Not reached yet.
    Pending,
    /// Reported at least once and not finished.
    Running,
    Done,
    Skipped,
}

/// Accumulated state of one step. `done` and `total` are high-water marks; see `apply`.
#[derive(Clone, Debug)]
struct Step {
    phase: CalcPhase,
    done: u64,
    total: u64,
    outcome: Option<Outcome>,
    started: Option<Instant>,
    /// Wall time the step took, kept after it ends so a finished run still
    /// shows where its time went.
    elapsed: Option<Duration>,
}

/// A step as the UI needs it.
#[derive(Clone, Copy, Debug)]
pub struct StepView {
    pub phase: CalcPhase,
    pub state: PhaseState,
    /// Completion in `0..=1`, or `None` when the step cannot estimate one.
    pub fraction: Option<f32>,
    pub done: u64,
    pub total: u64,
    pub eta: Option<Duration>,
    pub elapsed: Option<Duration>,
}

impl StepView {
    /// Compact readout for the caption line: `142 of 380 tiles · ~35s`.
    pub fn detail(&self) -> String {
        match self.state {
            PhaseState::Pending => "waiting".to_string(),
            PhaseState::Skipped => "nothing to do".to_string(),
            PhaseState::Done => match self.elapsed {
                Some(elapsed) => format!("done in {}", crate::node_work::format_eta(elapsed)),
                None => "done".to_string(),
            },
            PhaseState::Running => {
                let mut text = if self.total > 0 {
                    format!("{} of {} {}", self.done, self.total, self.phase.unit())
                } else {
                    "working".to_string()
                };
                if let Some(eta) = self.eta {
                    text.push_str(&format!(" · ~{}", crate::node_work::format_eta(eta)));
                }
                text
            }
        }
    }

    /// Full hover text: what the step is, where it is, and why it can be slow.
    pub fn tooltip(&self) -> String {
        format!(
            "{} — {}\n\n{}",
            self.phase.label(),
            self.detail(),
            self.phase.description()
        )
    }
}

/// The ordered steps of one run, and how far each has got.
#[derive(Clone, Debug, Default)]
pub struct PhaseTracker {
    steps: Vec<Step>,
}

/// Below these an estimate is guesswork, matching the per-node badge: a step
/// that has just started has no rate to extrapolate from.
const MIN_ELAPSED_FOR_ETA: Duration = Duration::from_millis(1500);
const MIN_FRACTION_FOR_ETA: f32 = 0.02;

impl PhaseTracker {
    fn new(phases: &[CalcPhase]) -> Self {
        Self {
            steps: phases
                .iter()
                .map(|&phase| Step {
                    phase,
                    done: 0,
                    total: 0,
                    outcome: None,
                    started: None,
                    elapsed: None,
                })
                .collect(),
        }
    }

    /// The steps a link recalculation walks.
    pub fn links() -> Self {
        Self::new(&[
            CalcPhase::NoiseFloors,
            CalcPhase::PlanningLinks,
            CalcPhase::FetchingLidar,
            CalcPhase::BuildingSurfaces,
            CalcPhase::PreparingLinkProfiles,
            CalcPhase::SolvingLinks,
        ])
    }

    /// The steps a coverage run walks.
    pub fn coverage() -> Self {
        Self::new(&[
            CalcPhase::FetchingTerrain,
            CalcPhase::PlanningSurfaces,
            CalcPhase::FetchingLidar,
            CalcPhase::BuildingSurfaces,
            CalcPhase::SamplingTerrain,
            CalcPhase::SolvingCoverage,
            CalcPhase::AssemblingMap,
        ])
    }

    /// Folds in one worker report. Counters only ever move forwards, so an
    /// out-of-order message cannot make a bar jump backwards.
    pub fn apply(&mut self, update: PhaseUpdate) {
        let Some(index) = self
            .steps
            .iter()
            .position(|step| step.phase == update.phase)
        else {
            return;
        };
        let step = &mut self.steps[index];
        if step.started.is_none() {
            step.started = Some(Instant::now());
        }
        step.done = step.done.max(update.done);
        step.total = step.total.max(update.total);
        // A counter that has reached its total is finished even if no explicit
        // report follows, which is how the node steps close themselves out.
        let outcome = update
            .outcome
            .or_else(|| (step.total > 0 && step.done >= step.total).then_some(Outcome::Done));
        if let Some(outcome) = outcome {
            step.outcome = Some(outcome);
            if step.elapsed.is_none() {
                step.elapsed = step.started.map(|started| started.elapsed());
            }
        }
    }

    /// Closes out the run: whatever never started never had to.
    pub fn finish(&mut self) {
        for step in &mut self.steps {
            if step.outcome.is_none() {
                step.outcome = Some(if step.started.is_some() {
                    Outcome::Done
                } else {
                    Outcome::Skipped
                });
                if step.elapsed.is_none() {
                    step.elapsed = step.started.map(|started| started.elapsed());
                }
            }
        }
    }

    fn view(&self, index: usize) -> StepView {
        let step = &self.steps[index];
        let state = match step.outcome {
            Some(Outcome::Done) => PhaseState::Done,
            Some(Outcome::Skipped) => PhaseState::Skipped,
            None if step.started.is_some() => PhaseState::Running,
            None => PhaseState::Pending,
        };
        let fraction = match state {
            PhaseState::Done | PhaseState::Skipped => Some(1.0),
            PhaseState::Pending => Some(0.0),
            PhaseState::Running if step.total > 0 => {
                Some((step.done as f32 / step.total as f32).clamp(0.0, 1.0))
            }
            // Running with no denominator: the planning walk knows neither how
            // many tiles it will find nor how long it will take.
            PhaseState::Running => None,
        };
        let eta = match (state, fraction, step.started) {
            (PhaseState::Running, Some(fraction), Some(started)) => {
                let waited = started.elapsed();
                if waited < MIN_ELAPSED_FOR_ETA || fraction < MIN_FRACTION_FOR_ETA {
                    None
                } else {
                    let total = waited.as_secs_f64() / fraction as f64;
                    Duration::try_from_secs_f64((total - waited.as_secs_f64()).max(0.0)).ok()
                }
            }
            _ => None,
        };
        StepView {
            phase: step.phase,
            state,
            fraction,
            done: step.done,
            total: step.total,
            eta,
            elapsed: step.elapsed,
        }
    }

    /// Every step in run order, including pending and finished ones.
    pub fn steps(&self) -> Vec<StepView> {
        (0..self.steps.len())
            .map(|index| self.view(index))
            .collect()
    }

    /// The furthest-along step still running, and its position in the sequence.
    ///
    /// The furthest along rather than the most recently reported: coverage
    /// alternates between sampling a chunk and solving it many times per node,
    /// and a caption that followed each report would flicker between the two
    /// while saying nothing new.
    pub fn active(&self) -> Option<(usize, StepView)> {
        (0..self.steps.len())
            .rev()
            .map(|index| (index, self.view(index)))
            .find(|(_, view)| view.state == PhaseState::Running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_run_is_all_pending() {
        let tracker = PhaseTracker::coverage();
        assert!(tracker.active().is_none());
        for step in tracker.steps() {
            assert_eq!(step.state, PhaseState::Pending);
            assert_eq!(step.detail(), "waiting");
        }
    }

    #[test]
    fn link_run_prepares_profiles_before_solving() {
        let phases: Vec<_> = PhaseTracker::links()
            .steps()
            .into_iter()
            .map(|step| step.phase)
            .collect();
        assert_eq!(
            phases,
            vec![
                CalcPhase::NoiseFloors,
                CalcPhase::PlanningLinks,
                CalcPhase::FetchingLidar,
                CalcPhase::BuildingSurfaces,
                CalcPhase::PreparingLinkProfiles,
                CalcPhase::SolvingLinks,
            ]
        );
    }

    #[test]
    fn a_report_names_what_the_run_is_doing() {
        let mut tracker = PhaseTracker::coverage();
        tracker.apply(PhaseUpdate::counted(CalcPhase::FetchingLidar, 142, 380));
        let (index, step) = tracker.active().expect("a live step");
        assert_eq!(index, 2);
        assert_eq!(step.phase, CalcPhase::FetchingLidar);
        assert_eq!(step.state, PhaseState::Running);
        assert!(step.detail().starts_with("142 of 380 tiles"));
    }

    /// Where `SolvingLinks` sits in `PhaseTracker::links()`. Named so that
    /// inserting a step ahead of it moves one constant rather than silently
    /// pointing these assertions at a neighbour.
    const SOLVING_LINKS: usize = 5;

    #[test]
    fn progress_never_moves_backwards() {
        let mut tracker = PhaseTracker::links();
        tracker.apply(PhaseUpdate::counted(CalcPhase::SolvingLinks, 80, 100));
        tracker.apply(PhaseUpdate::counted(CalcPhase::SolvingLinks, 20, 100));
        let step = tracker.steps()[SOLVING_LINKS];
        assert_eq!(step.done, 80);
        assert_eq!(step.fraction, Some(0.8));
    }

    #[test]
    fn a_full_counter_closes_its_own_step() {
        let mut tracker = PhaseTracker::links();
        tracker.apply(PhaseUpdate::counted(CalcPhase::NoiseFloors, 40, 40));
        assert_eq!(tracker.steps()[0].state, PhaseState::Done);
    }

    /// Coverage builds a surface, samples terrain, then solves for each node in
    /// turn, so the earlier steps run ahead of the later ones rather than
    /// finishing before they start. A later report must not claim the earlier
    /// step is over.
    #[test]
    fn interleaved_steps_keep_their_own_counters() {
        let mut tracker = PhaseTracker::coverage();
        tracker.apply(PhaseUpdate::counted(CalcPhase::BuildingSurfaces, 1, 3));
        tracker.apply(PhaseUpdate::counted(CalcPhase::SamplingTerrain, 1, 3));
        tracker.apply(PhaseUpdate::counted(CalcPhase::SolvingCoverage, 1, 3));
        tracker.apply(PhaseUpdate::counted(CalcPhase::BuildingSurfaces, 2, 3));

        let steps = tracker.steps();
        assert_eq!(steps[3].state, PhaseState::Running);
        assert_eq!(steps[3].fraction, Some(2.0 / 3.0));
        assert_eq!(steps[5].fraction, Some(1.0 / 3.0));
        // The caption names the furthest-along step, not the last one to
        // report, so it does not flicker as a node alternates between them.
        assert_eq!(
            tracker.active().expect("a live step").1.phase,
            CalcPhase::SolvingCoverage
        );
    }

    #[test]
    fn a_step_with_no_work_says_so_rather_than_looking_finished() {
        let mut tracker = PhaseTracker::coverage();
        tracker.apply(PhaseUpdate::skipped(CalcPhase::FetchingLidar));
        let step = tracker.steps()[2];
        assert_eq!(step.state, PhaseState::Skipped);
        assert_eq!(step.detail(), "nothing to do");
        assert_eq!(step.fraction, Some(1.0));
    }

    #[test]
    fn an_indeterminate_step_reports_no_fraction() {
        let mut tracker = PhaseTracker::coverage();
        tracker.apply(PhaseUpdate::started(CalcPhase::PlanningSurfaces));
        let step = tracker.steps()[1];
        assert_eq!(step.state, PhaseState::Running);
        assert_eq!(step.fraction, None);
        assert_eq!(step.eta, None);
        assert_eq!(step.detail(), "working");
    }

    #[test]
    fn an_estimate_extrapolates_from_the_rate_so_far() {
        let mut tracker = PhaseTracker::links();
        tracker.apply(PhaseUpdate::counted(CalcPhase::SolvingLinks, 0, 100));
        tracker.steps[SOLVING_LINKS].started = Some(Instant::now() - Duration::from_secs(10));
        tracker.apply(PhaseUpdate::counted(CalcPhase::SolvingLinks, 25, 100));
        let eta = tracker.steps()[SOLVING_LINKS].eta.expect("an estimate");
        assert!(
            (28..=32).contains(&eta.as_secs()),
            "estimated {}s remaining",
            eta.as_secs()
        );
    }

    #[test]
    fn finishing_a_run_leaves_nothing_looking_live() {
        let mut tracker = PhaseTracker::links();
        tracker.apply(PhaseUpdate::counted(CalcPhase::NoiseFloors, 1, 40));
        tracker.finish();
        assert!(tracker.active().is_none());
        let steps = tracker.steps();
        // Started and abandoned reads as done; never started reads as skipped,
        // so a run that never had to fetch anything says which it was.
        assert_eq!(steps[0].state, PhaseState::Done);
        assert_eq!(steps[2].state, PhaseState::Skipped);
    }

    #[test]
    fn a_report_for_a_step_this_run_does_not_have_is_ignored() {
        let mut tracker = PhaseTracker::links();
        tracker.apply(PhaseUpdate::counted(CalcPhase::AssemblingMap, 5, 10));
        assert!(tracker.active().is_none());
    }

    #[test]
    fn every_step_names_a_distinct_activity() {
        let phases = [
            CalcPhase::FetchingTerrain,
            CalcPhase::NoiseFloors,
            CalcPhase::PlanningLinks,
            CalcPhase::PlanningSurfaces,
            CalcPhase::FetchingLidar,
            CalcPhase::BuildingSurfaces,
            CalcPhase::SamplingTerrain,
            CalcPhase::PreparingLinkProfiles,
            CalcPhase::SolvingLinks,
            CalcPhase::SolvingCoverage,
            CalcPhase::AssemblingMap,
        ];
        let labels: std::collections::HashSet<_> =
            phases.iter().map(|phase| phase.label()).collect();
        assert_eq!(labels.len(), phases.len(), "step labels collide");
    }
}
