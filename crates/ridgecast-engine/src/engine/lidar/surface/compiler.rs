//! Production compiler timing and execution boundaries.
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Instant;
pub(super) mod cpu;
pub(crate) mod gpu;

/// Phases of a surface build, used for progress labels and per-stage timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildStage {
    Read,
    DecodeProject,
    Aggregate,
    Fill,
    Support,
    Upload,
    DispatchReadback,
    EncodeCompress,
    Write,
    ValidatePublish,
}

impl BuildStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "Reading cached LiDAR",
            Self::DecodeProject => "Decoding LiDAR",
            Self::Aggregate => "Binning returns",
            Self::Fill => "Filling surface gaps",
            Self::Support => "Retaining source evidence",
            Self::Upload => "Uploading surface data",
            Self::DispatchReadback => "GPU surface compilation",
            Self::EncodeCompress => "Compressing surfaces",
            Self::Write => "Writing surface cache",
            Self::ValidatePublish => "Validating surface cache",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StageTiming {
    pub stage: Option<BuildStage>,
    /// Summed across every span of this stage, so parallel work can exceed wall time.
    pub elapsed_seconds: f64,
    pub bytes: u64,
    pub items: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BuildTimings {
    pub stages: Vec<StageTiming>,
    /// Longest `Trace::run` observed; stage times that overlap are not subtracted from it.
    pub wall_seconds: f64,
}

type StageObserver = Arc<dyn Fn(BuildStage) + Send + Sync>;
/// Shared timing sink for one build. Clones share the same timings. `run` installs it as the
/// calling thread's current trace so `span` can find it; worker threads must re-enter it with
/// `capture_trace` and `run`, since the slot is thread-local.
#[derive(Clone, Default)]
pub struct Trace {
    timings: Arc<Mutex<BuildTimings>>,
    observer: Option<StageObserver>,
}
thread_local! {
    static CURRENT_TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

impl Trace {
    /// A trace sharing this one's timings whose observer also calls `observer` after any
    /// existing one.
    pub fn observing(&self, observer: impl Fn(BuildStage) + Send + Sync + 'static) -> Self {
        let previous = self.observer.clone();
        Self {
            timings: self.timings.clone(),
            observer: Some(Arc::new(move |stage| {
                if let Some(previous) = &previous {
                    previous(stage);
                }
                observer(stage);
            })),
        }
    }
    pub fn with_observer(observer: impl Fn(BuildStage) + Send + Sync + 'static) -> Self {
        Self {
            observer: Some(Arc::new(observer)),
            ..Self::default()
        }
    }
    /// Runs `work` with this trace current on this thread, restoring the previous trace on exit
    /// (including on panic), then records the elapsed wall time.
    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        let previous = CURRENT_TRACE.with(|trace| trace.replace(Some(self.clone())));
        struct Restore(Option<Trace>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT_TRACE.with(|trace| trace.replace(self.0.take()));
            }
        }
        let _restore = Restore(previous);
        let started = Instant::now();
        let result = work();
        let mut timings = self.timings.lock().unwrap_or_else(|e| e.into_inner());
        timings.wall_seconds = timings.wall_seconds.max(started.elapsed().as_secs_f64());
        result
    }
    pub fn snapshot(&self) -> BuildTimings {
        self.timings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Guard that adds its lifetime, bytes and items to the stage's timing when dropped.
pub struct StageSpan {
    trace: Option<Trace>,
    stage: BuildStage,
    started: Instant,
    bytes: u64,
    items: u64,
}
/// Starts timing `stage` against the current thread's trace (a no-op without one) and notifies
/// the trace's observer immediately. Overlapping spans of one stage accumulate into one entry.
pub fn span(stage: BuildStage, bytes: u64, items: u64) -> StageSpan {
    let trace = CURRENT_TRACE.with(|trace| trace.borrow().clone());
    if let Some(observer) = trace.as_ref().and_then(|trace| trace.observer.as_ref()) {
        observer(stage);
    }
    StageSpan {
        trace,
        stage,
        started: Instant::now(),
        bytes,
        items,
    }
}
impl Drop for StageSpan {
    fn drop(&mut self) {
        if let Some(trace) = &self.trace {
            let mut timings = trace.timings.lock().unwrap_or_else(|e| e.into_inner());
            let elapsed = self.started.elapsed().as_secs_f64();
            if let Some(existing) = timings
                .stages
                .iter_mut()
                .find(|s| s.stage == Some(self.stage))
            {
                existing.elapsed_seconds += elapsed;
                existing.bytes = existing.bytes.saturating_add(self.bytes);
                existing.items = existing.items.saturating_add(self.items);
            } else {
                timings.stages.push(StageTiming {
                    stage: Some(self.stage),
                    elapsed_seconds: elapsed,
                    bytes: self.bytes,
                    items: self.items,
                });
            }
        }
    }
}
/// The current thread's trace, for handing to worker threads that call `Trace::run` themselves.
pub fn capture_trace() -> Option<Trace> {
    CURRENT_TRACE.with(|trace| trace.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timings_keep_overlap_separate_from_wall() {
        let trace = Trace::default();
        trace.run(|| {
            let _read = span(BuildStage::Read, 100, 1);
            let _decode = span(BuildStage::DecodeProject, 0, 2);
        });
        let observed = trace.snapshot();
        assert_eq!(observed.stages.len(), 2);
        assert!(observed.wall_seconds > 0.0);
        assert_eq!(observed.stages.iter().map(|s| s.bytes).sum::<u64>(), 100);
    }
    #[test]
    fn timing_collection_preserves_build_outputs() {
        let trace = Trace::default();
        let output = trace.run(|| {
            let _span = span(BuildStage::Fill, 0, 4);
            vec![0.0_f32, -9999.0, 12.0]
        });
        assert_eq!(output, vec![0.0, -9999.0, 12.0]);
        assert_eq!(trace.snapshot().stages[0].items, 4);
        assert!(capture_trace().is_none());
    }
    #[test]
    fn failed_build_never_reports_successful_publication() {
        let trace = Trace::default();
        let result: Result<(), ()> = trace.run(|| {
            let _span = span(BuildStage::Read, 1, 1);
            Err(())
        });
        assert!(result.is_err());
        assert_eq!(trace.snapshot().stages.len(), 1);
        assert!(
            trace
                .snapshot()
                .stages
                .iter()
                .all(|s| s.stage != Some(BuildStage::ValidatePublish))
        );
    }
}
