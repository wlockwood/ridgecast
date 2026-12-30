//! Long operations, started and polled rather than awaited.
//!
//! Terrain-backed work takes minutes and may download gigabytes before it
//! produces anything. A request that blocked for that long would time out in any
//! client, so a site scan or a repeater search is a *job*: started, polled for
//! progress, and cancellable.
//!
//! # Cancellation
//!
//! The engine has two cancellation idioms and a job satisfies both from one
//! flag. [`crate::engine::site_finder::run_site_finder`] compares an
//! `AtomicU64` against a version it was handed, while
//! [`crate::repeater_path::cancelled`] treats anything other than
//! [`crate::repeater_path::ACTIVE`] as cancelled. `ACTIVE` is `1`, so a job runs
//! with the flag at `1` (passing `1` as the site finder's version) and cancels by
//! storing `0`. [`CancellationToken`] is mirrored alongside it for the
//! `analysis` layer, which uses its own `AtomicBool`.

use crate::analysis::jobs::CancellationToken;
use crate::jobs::Wake;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// How many finished jobs are kept for later collection.
///
/// A server can run for days, and every finished job holds its whole result in
/// memory. The oldest finished job is dropped past this point; a caller that
/// wants to keep a result should read it or export it.
const RETAINED_FINISHED_JOBS: usize = 32;
/// Includes cancelling workers until they actually stop and release their memory.
const MAX_ACTIVE_JOBS: usize = 4;

/// Handle for a started operation. Opaque: do not parse it.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct JobId(String);

impl JobId {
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
}

impl std::fmt::Display for JobId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// How far a job has got, when it can say.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Progress {
    pub completed: u64,
    /// `None` while the total is not yet known, which is normal during a
    /// terrain-download phase.
    pub total: Option<u64>,
}

impl Progress {
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total.filter(|total| *total > 0)?;
        Some((self.completed as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// What a job is doing, or what it produced.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobState {
    Running {
        /// What the job is doing now, in words a person can read.
        phase: String,
        progress: Option<Progress>,
    },
    Succeeded {
        result: serde_json::Value,
    },
    Failed {
        error: String,
    },
    /// Cancelled by a caller. `partial` is reserved for a result a worker chose to keep, since a
    /// scan stopped early is often still useful; `JobStore::spawn` currently always leaves it
    /// `None` because a worker that returns `Err` has no channel to hand one back.
    Cancelled {
        partial: Option<serde_json::Value>,
    },
}

impl JobState {
    pub fn is_finished(&self) -> bool {
        !matches!(self, Self::Running { .. })
    }
}

/// A job's identity, state and timing, as reported to a caller.
#[derive(Clone, Debug, serde::Serialize)]
pub struct JobReport {
    pub job_id: JobId,
    /// Which operation this is, e.g. `site_finder`.
    pub kind: &'static str,
    /// What the job was asked to do, for a caller holding several at once.
    pub label: String,
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub state: JobState,
}

/// The mutable half of a job, shared between the worker and its poller.
struct JobInner {
    kind: &'static str,
    label: String,
    started: Instant,
    finished_at: Mutex<Option<Instant>>,
    state: Mutex<JobState>,
    cancel: Arc<AtomicU64>,
    token: CancellationToken,
}

impl JobInner {
    fn request_cancel(&self) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        if state.is_finished() {
            return false;
        }
        self.cancel.store(0, Ordering::Relaxed);
        self.token.cancel();
        true
    }

    fn elapsed_ms(&self) -> u64 {
        let end = self
            .finished_at
            .lock()
            .ok()
            .and_then(|finished| *finished)
            .unwrap_or_else(Instant::now);
        end.duration_since(self.started).as_millis() as u64
    }
}

/// What a worker uses to report progress and notice cancellation.
#[derive(Clone)]
pub struct JobContext {
    inner: Arc<JobInner>,
}

impl JobContext {
    /// For synchronous embedding in a caller-owned worker without a job store.
    pub fn standalone(kind: &'static str, label: impl Into<String>) -> Self {
        let inner = Arc::new(JobInner {
            kind,
            label: label.into(),
            started: Instant::now(),
            finished_at: Mutex::new(None),
            state: Mutex::new(JobState::Running {
                phase: "starting".to_string(),
                progress: None,
            }),
            cancel: Arc::new(AtomicU64::new(crate::repeater_path::ACTIVE)),
            token: CancellationToken::new(),
        });
        Self { inner }
    }

    /// The generation flag the engine expects, holding
    /// [`crate::repeater_path::ACTIVE`] while the job runs.
    pub fn cancel_flag(&self) -> Arc<AtomicU64> {
        self.inner.cancel.clone()
    }

    /// The version to pass alongside [`JobContext::cancel_flag`] to engine
    /// functions that compare the flag against a version.
    pub fn version(&self) -> u64 {
        crate::repeater_path::ACTIVE
    }

    /// The `analysis` layer's cancellation token, kept in step with the flag.
    pub fn token(&self) -> CancellationToken {
        self.inner.token.clone()
    }

    /// True once any value other than `ACTIVE` is stored in the flag (cancel stores 0).
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancel.load(Ordering::Relaxed) != crate::repeater_path::ACTIVE
    }

    /// Returns an error when the job has been cancelled, for use with `?`.
    pub fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err("cancelled".to_string())
        } else {
            Ok(())
        }
    }

    /// A no-op wake. A headless job reads its worker channel directly, so it has
    /// nothing to repaint; see [`Wake`].
    pub fn wake(&self) -> Wake {
        Wake::noop()
    }

    /// Records what the job is doing now, discarding any stale progress count.
    pub fn set_phase(&self, phase: impl Into<String>) {
        if let Ok(mut state) = self.inner.state.lock()
            && !state.is_finished()
        {
            *state = JobState::Running {
                phase: phase.into(),
                progress: None,
            };
        }
    }

    /// Records how far the current phase has got.
    pub fn set_progress(&self, completed: u64, total: Option<u64>) {
        if let Ok(mut state) = self.inner.state.lock()
            && let JobState::Running { progress, .. } = &mut *state
        {
            *progress = Some(Progress { completed, total });
        }
    }
}

/// The jobs a caller has started.
#[derive(Default)]
pub struct JobStore {
    jobs: Mutex<HashMap<JobId, Arc<JobInner>>>,
    /// Insertion order, so the oldest finished job can be evicted.
    order: Mutex<Vec<JobId>>,
    /// How many jobs of each kind have been started, so handles read as a
    /// sequence within their kind.
    counts: Mutex<HashMap<&'static str, u64>>,
}

impl JobStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts `work` on its own thread and returns immediately.
    ///
    /// Fails without starting anything when `MAX_ACTIVE_JOBS` are already running (cancelled
    /// jobs count until their worker actually returns).
    ///
    /// A panic in `work` becomes a failed job rather than taking the server
    /// down: this code runs downloaded terrain and user-authored networks
    /// through numeric models, and a single bad tile should not end the process.
    pub fn spawn<F>(
        &self,
        kind: &'static str,
        label: impl Into<String>,
        work: F,
    ) -> Result<JobId, String>
    where
        F: FnOnce(JobContext) -> Result<serde_json::Value, String> + Send + 'static,
    {
        // Some existing workers deliberately return useful partial results.
        self.spawn_inner(kind, label, work, |_, result| Ok(result.take()))
    }

    /// Run work off-lock. If cancellation hasn't won, commit the artifact and
    /// publish success under the same lock as cancel and cancel_all. The commit
    /// must be short, must not reenter this store or context, and must perform
    /// any fallible preparation before mutating the artifact store.
    pub fn spawn_with_commit<T, F, C>(
        &self,
        kind: &'static str,
        label: impl Into<String>,
        work: F,
        commit: C,
    ) -> Result<JobId, String>
    where
        F: FnOnce(JobContext) -> Result<T, String> + Send + 'static,
        C: FnOnce(T) -> Result<serde_json::Value, String> + Send + 'static,
    {
        self.spawn_with_borrowed_commit(
            kind,
            label,
            move |context| work(context).map(Some),
            move |prepared| commit(prepared.take().ok_or("Missing prepared result.")?),
        )
    }

    /// Keep ownership on the worker until the publication lock is released,
    /// including on cancellation, failed validation and panics during commit.
    pub fn spawn_with_borrowed_commit<T, F, C>(
        &self,
        kind: &'static str,
        label: impl Into<String>,
        work: F,
        commit: C,
    ) -> Result<JobId, String>
    where
        F: FnOnce(JobContext) -> Result<T, String> + Send + 'static,
        C: FnOnce(&mut T) -> Result<serde_json::Value, String> + Send + 'static,
    {
        self.spawn_inner(kind, label, work, move |context, prepared| {
            context.check()?;
            commit(prepared)
        })
    }

    fn spawn_inner<T, F, C>(
        &self,
        kind: &'static str,
        label: impl Into<String>,
        work: F,
        publish: C,
    ) -> Result<JobId, String>
    where
        F: FnOnce(JobContext) -> Result<T, String> + Send + 'static,
        C: FnOnce(&JobContext, &mut T) -> Result<serde_json::Value, String> + Send + 'static,
    {
        // Numbered per kind, not globally. A global counter produced `coverage-1`
        // followed by `site_finder-2`, which reads as a missing `site_finder-1` and
        // invites a caller to guess at handles it was never given.
        let ordinal = {
            let mut counts = self
                .counts
                .lock()
                .map_err(|_| "the job store is poisoned; restart the server".to_string())?;
            let next = counts.entry(kind).or_insert(0);
            *next += 1;
            *next
        };
        let id = JobId(format!("{kind}-{ordinal}"));
        let inner = JobContext::standalone(kind, label).inner;

        {
            let mut jobs = self.lock_jobs()?;
            let active = jobs
                .values()
                .filter(|job| {
                    job.state
                        .lock()
                        .map(|state| !state.is_finished())
                        .unwrap_or(true)
                })
                .count();
            if active >= MAX_ACTIVE_JOBS {
                return Err(format!(
                    "The server already has {MAX_ACTIVE_JOBS} active jobs; collect or cancel a job and wait for it to finish before starting another."
                ));
            }
            jobs.insert(id.clone(), inner.clone());
            let mut order = self
                .order
                .lock()
                .map_err(|_| "the job store is poisoned; restart the server".to_string())?;
            order.push(id.clone());
            evict_finished(&mut jobs, &mut order);
        }

        let context = JobContext {
            inner: inner.clone(),
        };
        let worker_inner = inner.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("ridgecast-{kind}"))
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(context.clone())
                }));
                let mut staged = None;
                if let Ok(mut state) = worker_inner.state.lock() {
                    let outcome = outcome.and_then(|prepared| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            prepared.and_then(|value| publish(&context, staged.insert(value)))
                        }))
                    });
                    *state = match outcome {
                        Ok(Ok(result)) => JobState::Succeeded { result },
                        // A cancelled worker reports whatever error it happened to
                        // stop with; the cancellation is the useful fact, not the
                        // message, so the error is dropped here.
                        Ok(Err(_)) if context.is_cancelled() => {
                            JobState::Cancelled { partial: None }
                        }
                        Ok(Err(error)) => JobState::Failed { error },
                        Err(_) => JobState::Failed {
                            error: "the operation panicked; see the server log".to_string(),
                        },
                    };
                }
                drop(staged);
                if let Ok(mut finished) = worker_inner.finished_at.lock() {
                    *finished = Some(Instant::now());
                }
            });
        if let Err(error) = spawned {
            let error = format!("could not start a worker thread: {error}");
            if let Ok(mut state) = inner.state.lock() {
                *state = JobState::Failed {
                    error: error.clone(),
                };
            }
            if let Ok(mut finished) = inner.finished_at.lock() {
                *finished = Some(Instant::now());
            }
            return Err(error);
        }

        Ok(id)
    }

    fn lock_jobs(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<JobId, Arc<JobInner>>>, String> {
        self.jobs
            .lock()
            .map_err(|_| "the job store is poisoned; restart the server".to_string())
    }

    fn inner(&self, id: &JobId) -> Result<Arc<JobInner>, String> {
        self.lock_jobs()?.get(id).cloned().ok_or_else(|| {
            format!(
                "no job {id}. It may have finished long enough ago to be dropped; use list_jobs."
            )
        })
    }

    /// The current state of one job.
    pub fn report(&self, id: &JobId) -> Result<JobReport, String> {
        let inner = self.inner(id)?;
        Ok(report_for(id, &inner))
    }

    /// Every job still retained, newest first. Ordering is by start time, with the numeric
    /// per-kind ordinal breaking ties, so `coverage-10` precedes `coverage-9` rather than
    /// the other way round as a text comparison of the handles would put them.
    pub fn list(&self) -> Result<Vec<JobReport>, String> {
        let jobs = self.lock_jobs()?;
        let mut entries: Vec<(Instant, u64, JobReport)> = jobs
            .iter()
            .map(|(id, inner)| {
                let ordinal = id
                    .as_str()
                    .rsplit('-')
                    .next()
                    .and_then(|tail| tail.parse::<u64>().ok())
                    .unwrap_or(0);
                (inner.started, ordinal, report_for(id, inner))
            })
            .collect();
        entries.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then(right.1.cmp(&left.1))
                .then_with(|| right.2.job_id.cmp(&left.2.job_id))
        });
        Ok(entries.into_iter().map(|(_, _, report)| report).collect())
    }

    /// Asks a job to stop. Returns whether it was still running.
    ///
    /// Cancellation is cooperative: the worker notices at its next check, so a
    /// job may stay `Running` briefly after this returns.
    pub fn cancel(&self, id: &JobId) -> Result<bool, String> {
        Ok(self.inner(id)?.request_cancel())
    }

    /// Cancels every running job. Used when a server shuts down.
    pub fn cancel_all(&self) {
        if let Ok(jobs) = self.lock_jobs() {
            for inner in jobs.values() {
                inner.request_cancel();
            }
        }
    }
}

fn report_for(id: &JobId, inner: &Arc<JobInner>) -> JobReport {
    let state = inner
        .state
        .lock()
        .map(|state| state.clone())
        .unwrap_or(JobState::Failed {
            error: "the job state is poisoned".to_string(),
        });
    JobReport {
        job_id: id.clone(),
        kind: inner.kind,
        label: inner.label.clone(),
        elapsed_ms: inner.elapsed_ms(),
        state,
    }
}

/// Drops the oldest finished jobs once more than [`RETAINED_FINISHED_JOBS`] are
/// held. Running jobs are never evicted.
fn evict_finished(jobs: &mut HashMap<JobId, Arc<JobInner>>, order: &mut Vec<JobId>) {
    let finished_count = jobs
        .values()
        .filter(|inner| {
            inner
                .state
                .lock()
                .map(|state| state.is_finished())
                .unwrap_or(true)
        })
        .count();
    let mut excess = finished_count.saturating_sub(RETAINED_FINISHED_JOBS);
    if excess == 0 {
        return;
    }
    // `order` is oldest-first, so the oldest finished jobs go first; a poisoned state lock
    // counts as finished so a wedged job cannot pin its slot forever.
    order.retain(|id| {
        if excess == 0 {
            return true;
        }
        let is_finished = jobs
            .get(id)
            .map(|inner| {
                inner
                    .state
                    .lock()
                    .map(|state| state.is_finished())
                    .unwrap_or(true)
            })
            .unwrap_or(false);
        if is_finished {
            jobs.remove(id);
            excess -= 1;
            false
        } else {
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn wait_for_finish(store: &JobStore, id: &JobId) -> JobReport {
        for _ in 0..600 {
            let report = store.report(id).unwrap();
            if report.state.is_finished() {
                return report;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("job {id} never finished");
    }

    #[test]
    fn coverage_archive_rejection_retires_staged_owner_outside_job_lock() {
        struct Probe(JobContext, std::sync::mpsc::Sender<bool>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let unlocked = self.0.inner.state.try_lock().is_ok();
                let _ = self.1.send(unlocked);
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let store = JobStore::new();
        let id = store
            .spawn_with_borrowed_commit(
                "archive",
                "discard",
                move |ctx| Ok(Probe(ctx, tx)),
                |_| Err("rejected".into()),
            )
            .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(matches!(
            wait_for_finish(&store, &id).state,
            JobState::Failed { .. }
        ));
    }

    #[test]
    fn a_successful_job_carries_its_result() {
        let store = JobStore::new();
        let id = store
            .spawn("test", "adds numbers", |_context| {
                Ok(serde_json::json!({ "sum": 3 }))
            })
            .unwrap();
        let report = wait_for_finish(&store, &id);
        match report.state {
            JobState::Succeeded { result } => assert_eq!(result["sum"], 3),
            other => panic!("expected success, got {other:?}"),
        }
    }

    #[test]
    fn an_error_becomes_a_failed_job() {
        let store = JobStore::new();
        let id = store
            .spawn("test", "fails", |_context| Err("no terrain".to_string()))
            .unwrap();
        match wait_for_finish(&store, &id).state {
            JobState::Failed { error } => assert_eq!(error, "no terrain"),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn a_panic_becomes_a_failed_job_rather_than_killing_the_server() {
        let store = JobStore::new();
        let id = store
            .spawn("test", "panics", |_context| {
                panic!("bad tile");
            })
            .unwrap();
        match wait_for_finish(&store, &id).state {
            JobState::Failed { error } => assert!(error.contains("panicked"), "{error}"),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn a_cancelled_job_reports_cancellation_not_failure() {
        let store = JobStore::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let id = store
            .spawn("test", "waits then checks", move |context| {
                let _ = release_rx.recv();
                context.check()?;
                Ok(serde_json::Value::Null)
            })
            .unwrap();
        assert!(store.cancel(&id).unwrap());
        let _ = release_tx.send(());
        match wait_for_finish(&store, &id).state {
            JobState::Cancelled { .. } => {}
            other => panic!("expected cancellation, got {other:?}"),
        }
    }

    #[test]
    fn a_worker_sees_the_active_sentinel_until_it_is_cancelled() {
        let store = JobStore::new();
        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let id = store
            .spawn("test", "reports the flag", move |context| {
                let flag = context.cancel_flag();
                let _ = observed_tx.send(flag.load(Ordering::Relaxed));
                let _ = release_rx.recv();
                let _ = observed_tx.send(flag.load(Ordering::Relaxed));
                Ok(serde_json::Value::Null)
            })
            .unwrap();

        // While running the flag must equal the version the engine is handed,
        // or the site finder would treat the scan as superseded immediately.
        assert_eq!(observed_rx.recv().unwrap(), crate::repeater_path::ACTIVE);
        store.cancel(&id).unwrap();
        let _ = release_tx.send(());
        assert_ne!(observed_rx.recv().unwrap(), crate::repeater_path::ACTIVE);
        // Plain spawn preserves intentional results returned after cancellation.
        assert!(matches!(
            wait_for_finish(&store, &id).state,
            JobState::Succeeded { .. }
        ));
    }

    #[test]
    fn progress_is_visible_while_the_job_runs() {
        let store = JobStore::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let id = store
            .spawn("test", "counts", move |context| {
                context.set_phase("scanning");
                context.set_progress(40, Some(100));
                let _ = ready_tx.send(());
                let _ = release_rx.recv();
                Ok(serde_json::Value::Null)
            })
            .unwrap();
        ready_rx.recv().unwrap();
        match store.report(&id).unwrap().state {
            JobState::Running { phase, progress } => {
                assert_eq!(phase, "scanning");
                let progress = progress.expect("progress was set");
                assert_eq!(progress.completed, 40);
                assert_eq!(progress.fraction(), Some(0.4));
            }
            other => panic!("expected the job to be running, got {other:?}"),
        }
        let _ = release_tx.send(());
        wait_for_finish(&store, &id);
    }

    #[test]
    fn cancelling_an_unknown_job_says_how_to_find_the_real_ones() {
        let store = JobStore::new();
        let error = store.cancel(&JobId("nope-1".to_string())).unwrap_err();
        assert!(error.contains("list_jobs"), "{error}");
    }

    #[test]
    fn list_orders_newest_first_with_numeric_ordinals() {
        let store = JobStore::new();
        let mut ids = Vec::new();
        for _ in 0..11 {
            let id = store
                .spawn("test", "trivial", |_context| Ok(serde_json::Value::Null))
                .unwrap();
            wait_for_finish(&store, &id);
            ids.push(id);
        }
        let listed: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|report| report.job_id.to_string())
            .collect();
        let expected: Vec<String> = ids.iter().rev().map(|id| id.to_string()).collect();
        assert_eq!(listed, expected);
        assert_eq!(listed[0], "test-11");
        assert_eq!(listed[1], "test-10");
        assert_eq!(listed[2], "test-9");
    }

    #[test]
    fn finished_jobs_do_not_accumulate_without_bound() {
        let store = JobStore::new();
        let mut ids = Vec::new();
        for _ in 0..(RETAINED_FINISHED_JOBS + 8) {
            let id = store
                .spawn("test", "trivial", |_context| Ok(serde_json::Value::Null))
                .unwrap();
            wait_for_finish(&store, &id);
            ids.push(id);
        }
        // One more spawn triggers the sweep that bounds the retained set.
        let last = store
            .spawn("test", "trivial", |_context| Ok(serde_json::Value::Null))
            .unwrap();
        wait_for_finish(&store, &last);
        assert!(
            store.list().unwrap().len() <= RETAINED_FINISHED_JOBS + 1,
            "retained {} jobs",
            store.list().unwrap().len()
        );
        // The most recent job is always still there.
        assert!(store.report(&last).is_ok());
    }

    #[test]
    fn active_jobs_are_bounded_until_cancelled_workers_really_finish() {
        let store = JobStore::new();
        let mut waiting = Vec::new();
        for _ in 0..MAX_ACTIVE_JOBS {
            let (tx, rx) = std::sync::mpsc::channel();
            let id = store
                .spawn("bounded", "waiting", move |ctx| {
                    let _ = rx.recv();
                    ctx.check()?;
                    Ok(serde_json::Value::Null)
                })
                .unwrap();
            waiting.push((id, tx));
        }
        assert!(
            store
                .spawn("bounded", "overflow", |_| Ok(serde_json::Value::Null))
                .unwrap_err()
                .contains("active jobs")
        );
        assert!(store.cancel(&waiting[0].0).unwrap());
        assert!(
            store
                .spawn("bounded", "still stopping", |_| Ok(serde_json::Value::Null))
                .is_err()
        );
        waiting[0].1.send(()).unwrap();
        wait_for_finish(&store, &waiting[0].0);
        let replacement = store
            .spawn("bounded", "replacement", |_| Ok(serde_json::Value::Null))
            .unwrap();
        wait_for_finish(&store, &replacement);
        for (id, tx) in waiting.into_iter().skip(1) {
            tx.send(()).unwrap();
            wait_for_finish(&store, &id);
        }
    }

    #[test]
    fn progress_without_a_total_has_no_fraction() {
        let progress = Progress {
            completed: 12,
            total: None,
        };
        assert_eq!(progress.fraction(), None);
    }

    #[test]
    fn handles_are_numbered_within_their_kind_not_globally() {
        // A global counter produced `coverage-1` then `site_finder-2`, which reads
        // as a missing `site_finder-1`; the gap invited guessing at handles.
        let store = JobStore::new();
        let first_coverage = store
            .spawn("coverage", "a", |_context| Ok(serde_json::Value::Null))
            .unwrap();
        let first_scan = store
            .spawn("site_finder", "b", |_context| Ok(serde_json::Value::Null))
            .unwrap();
        let second_scan = store
            .spawn("site_finder", "c", |_context| Ok(serde_json::Value::Null))
            .unwrap();
        assert_eq!(first_coverage.as_str(), "coverage-1");
        assert_eq!(first_scan.as_str(), "site_finder-1");
        assert_eq!(second_scan.as_str(), "site_finder-2");
    }
}
