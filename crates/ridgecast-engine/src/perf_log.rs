//! Append-only log of how long background tasks took and how much caching
//! spared them: one JSON object per line in the app config folder.
//!
//! Each record describes a whole task run — what it was, how big, how long each
//! phase took, what it reused from each cache, and whether it finished — so the
//! file can be analyzed with jq or a notebook without reassembling events.
//! Lines are appended on a writer thread of their own, so recording never
//! blocks a worker, let alone the UI.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::SyncSender;
use std::sync::{LazyLock, OnceLock};
use std::time::Instant;

/// Past this size the log becomes `performance-log.1.jsonl`, replacing the
/// previous one, and a new log starts. Two files bound it at about 20 MB.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

static AUTOMATION_LOG: OnceLock<std::path::PathBuf> = OnceLock::new();

/// A headless process with its own cache should keep diagnostics there as well.
/// Like the cache itself, this is configured once before starting workers.
pub(crate) fn use_cache_root(root: &Path) {
    let _ = AUTOMATION_LOG.set(root.join("performance-log.jsonl"));
}

/// The current log file.
pub fn log_path() -> std::path::PathBuf {
    AUTOMATION_LOG
        .get()
        .cloned()
        .unwrap_or_else(crate::shared_config::performance_log_path)
}

/// Counters that only ever increase, read before and after a task so the
/// record can say what that task cost. They are process-wide: work by tasks
/// running at the same time is counted in each of them.
#[derive(Clone, Copy, Default)]
struct Counters {
    terrain_decodes: u64,
    terrain_decode_ms: u64,
    surface_memory_hits: u64,
    surface_disk_hits: u64,
    surface_area_reuses: u64,
    surface_builds: u64,
    surface_failures: u64,
}

impl Counters {
    fn now() -> Self {
        let (terrain_decodes, terrain_decode_ms) =
            crate::engine::terrain::fetcher_disk_decode_totals();
        let surfaces = crate::engine::itm_dsm::reuse_counters();
        Self {
            terrain_decodes,
            terrain_decode_ms,
            surface_memory_hits: surfaces.memory_hits,
            surface_disk_hits: surfaces.disk_hits,
            surface_area_reuses: surfaces.area_reuses,
            surface_builds: surfaces.builds,
            surface_failures: surfaces.failures,
        }
    }
}

/// `seconds` is `None` while the phase is still running; `skipped` is only meaningful then.
struct PhaseTiming {
    started: Instant,
    seconds: Option<f64>,
    skipped: bool,
}

/// One task run, written when dropped. A record that was never marked
/// finished or failed is written as canceled, so abandoned runs still appear.
pub struct TaskRecord {
    kind: &'static str,
    started_unix_s: u64,
    started: Instant,
    before: Counters,
    phases: BTreeMap<String, PhaseTiming>,
    fields: serde_json::Map<String, serde_json::Value>,
    outcome: Option<String>,
}

impl TaskRecord {
    /// Begins timing a task of the given `kind` (a stable label such as `link_solve`) and
    /// snapshots the process-wide cache counters. Hold it for the task's lifetime: the record is
    /// written on drop.
    pub fn start(kind: &'static str) -> Self {
        Self {
            kind,
            started_unix_s: crate::timestamp::now_unix_seconds(),
            started: Instant::now(),
            before: Counters::now(),
            phases: BTreeMap::new(),
            fields: serde_json::Map::new(),
            outcome: None,
        }
    }

    /// Sets a field describing the task, such as its size or what it reused.
    pub fn set(&mut self, key: &str, value: impl Into<serde_json::Value>) {
        self.fields.insert(key.to_owned(), value.into());
    }

    /// Adds to a numeric field.
    pub fn add(&mut self, key: &str, amount: u64) {
        let total = self.fields.get(key).and_then(|v| v.as_u64()).unwrap_or(0) + amount;
        self.fields.insert(key.to_owned(), total.into());
    }

    /// Notes progress in a phase; its timing runs from the first report.
    pub fn phase_running(&mut self, phase: &str) {
        self.phases.entry(phase.to_owned()).or_insert(PhaseTiming {
            started: Instant::now(),
            seconds: None,
            skipped: false,
        });
    }

    /// Ends a phase. A phase never reported running took no time of its own.
    pub fn phase_done(&mut self, phase: &str) {
        let timing = self.phases.entry(phase.to_owned()).or_insert(PhaseTiming {
            started: Instant::now(),
            seconds: None,
            skipped: false,
        });
        timing
            .seconds
            .get_or_insert(timing.started.elapsed().as_secs_f64());
    }

    /// Marks a phase as not needed (logged as `"skipped"`), unless it already finished.
    pub fn phase_skipped(&mut self, phase: &str) {
        let timing = self.phases.entry(phase.to_owned()).or_insert(PhaseTiming {
            started: Instant::now(),
            seconds: None,
            skipped: false,
        });
        if timing.seconds.is_none() {
            timing.skipped = true;
        }
    }

    /// Records success. Without this or `failed`, the record is logged as `canceled`.
    pub fn finished(&mut self) {
        self.outcome = Some("finished".into());
    }

    pub fn failed(&mut self, reason: impl Into<String>) {
        self.outcome = Some("failed".into());
        self.set("failure", reason.into());
    }

    fn to_json(&self) -> serde_json::Value {
        let after = Counters::now();
        let delta = |a: u64, b: u64| a.saturating_sub(b);
        let phases: serde_json::Map<_, _> = self
            .phases
            .iter()
            .map(|(name, timing)| {
                let value = match (timing.seconds, timing.skipped) {
                    (Some(seconds), _) => round(seconds).into(),
                    (None, true) => "skipped".into(),
                    // Still running when the task ended: it was interrupted.
                    (None, false) => serde_json::json!({
                        "interrupted_after_s": round(timing.started.elapsed().as_secs_f64())
                    }),
                };
                (name.clone(), value)
            })
            .collect();
        serde_json::json!({
            "task": self.kind,
            "started": crate::timestamp::format_utc(self.started_unix_s),
            "duration_s": round(self.started.elapsed().as_secs_f64()),
            "outcome": self.outcome.as_deref().unwrap_or("canceled"),
            "app_version": crate::version::PKG_VERSION,
            "phases_s": phases,
            "details": self.fields,
            "process_cache_activity": {
                "terrain_tiles_decoded": delta(after.terrain_decodes, self.before.terrain_decodes),
                "terrain_decode_s": round(
                    delta(after.terrain_decode_ms, self.before.terrain_decode_ms) as f64 / 1000.0
                ),
                "lidar_surfaces_from_memory": delta(after.surface_memory_hits, self.before.surface_memory_hits),
                "lidar_surfaces_from_disk": delta(after.surface_disk_hits, self.before.surface_disk_hits),
                "lidar_surfaces_covered_by_larger": delta(after.surface_area_reuses, self.before.surface_area_reuses),
                "lidar_surfaces_built": delta(after.surface_builds, self.before.surface_builds),
                "lidar_surface_failures": delta(after.surface_failures, self.before.surface_failures),
            },
        })
    }
}

impl Drop for TaskRecord {
    fn drop(&mut self) {
        submit(self.to_json().to_string());
    }
}

/// Rounds to milliseconds, keeping the log compact.
fn round(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// Sender to the single log-writer thread, or `None` if the thread could not start (records are
/// then silently dropped). The path is resolved once, when the first record is submitted.
static WRITER: LazyLock<Option<SyncSender<String>>> = LazyLock::new(|| {
    // Diagnostics are best effort. A stalled disk must not back up calculations.
    let (sender, receiver) = std::sync::mpsc::sync_channel::<String>(128);
    let spawned = std::thread::Builder::new()
        .name("performance-log".into())
        .spawn(move || {
            let path = log_path();
            for line in receiver {
                if let Err(error) = append_line(&path, &line, MAX_LOG_BYTES) {
                    eprintln!(
                        "[Performance log] Could not write {}: {error}",
                        path.display()
                    );
                }
            }
        });
    spawned.is_ok().then_some(sender)
});

fn submit(line: String) {
    // Tests run real solves; their records must not land in the user's log.
    if cfg!(test) {
        return;
    }
    if let Some(sender) = WRITER.as_ref() {
        let _ = sender.try_send(line);
    }
}

/// Appends one line, first rotating a log that has reached `max_bytes`.
fn append_line(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() >= max_bytes) {
        std::fs::rename(path, path.with_extension("1.jsonl"))?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // One write per record, so concurrent writers interleave whole lines.
    file.write_all(format!("{line}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_describe_phases_details_and_outcome() {
        let mut record = TaskRecord::start("link_solve");
        record.set("nodes", 17);
        record.add("links", 40);
        record.add("links", 26);
        record.phase_running("PlanningLinks");
        record.phase_done("PlanningLinks");
        record.phase_skipped("FetchingLidar");
        record.phase_running("SolvingLinks");
        let json = record.to_json();
        assert_eq!(json["task"], "link_solve");
        assert_eq!(json["outcome"], "canceled", "an unfinished run says so");
        assert_eq!(json["details"]["nodes"], 17);
        assert_eq!(json["details"]["links"], 66);
        assert!(json["phases_s"]["PlanningLinks"].is_number());
        assert_eq!(json["phases_s"]["FetchingLidar"], "skipped");
        assert!(json["phases_s"]["SolvingLinks"]["interrupted_after_s"].is_number());
        record.finished();
        assert_eq!(record.to_json()["outcome"], "finished");
    }

    #[test]
    fn a_full_log_rotates_into_one_previous_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("performance-log.jsonl");
        append_line(&path, "{\"n\":1}", 5).unwrap();
        append_line(&path, "{\"n\":2}", 5).unwrap();
        append_line(&path, "{\"n\":3}", 5).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"n\":3}\n");
        assert_eq!(
            std::fs::read_to_string(root.path().join("performance-log.1.jsonl")).unwrap(),
            "{\"n\":2}\n"
        );
    }
}
