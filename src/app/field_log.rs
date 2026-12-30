//! One bounded job at a time. A result belongs to the exact document and
//! prediction settings it was computed with, even while an edit is pending.
mod window;
use super::{NetworkCommand, RidgeCastApp};
use crate::{
    analysis::field::{Comparison, Mapping, Metric, Request, Sources, Table},
    engine::{landcover::LandCoverConfig, propagation::PropagationSettings},
    graph::models::{NodeProfile, SystemProfile},
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};
type Systems = Arc<HashMap<String, SystemProfile>>;
struct Stamp {
    epoch: u64,
    revision: u64,
    topology: u64,
    frequency: f64,
    receiver: NodeProfile,
    clutter: LandCoverConfig,
    propagation: PropagationSettings,
}
impl Stamp {
    fn current(&self, app: &RidgeCastApp) -> bool {
        self.epoch == app.network_document.epoch
            && self.revision == app.network_document.authored_revision()
            && self.topology == app.mesh.topology_revision()
            && self.frequency == app.mesh.frequency_mhz
            && self.receiver == app.coverage_settings.test_node
            && self.clutter == app.land_cover_config
            && self.propagation == app.radio_settings.propagation_settings
    }
}
enum Reply {
    Table(Option<Arc<Table>>),
    Compared(Arc<Comparison>),
    Prepared(Systems),
}
struct Job {
    rx: mpsc::Receiver<Result<Reply, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
#[derive(Default)]
pub(crate) struct State {
    pub open: bool,
    job: Option<Job>,
    table: Option<Arc<Table>>,
    report: Option<Arc<Comparison>>,
    stamp: Option<Stamp>,
    request: Option<Request>,
    status: String,
    overlay: bool,
}
impl State {
    pub fn preview(&self) -> Option<Arc<Comparison>> {
        if self.overlay {
            self.report.clone()
        } else {
            None
        }
    }
    fn clear_result(&mut self) {
        self.stamp = None;
        if let Some(data) = self.report.take() {
            rayon::spawn(move || drop(data));
        }
    }
    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
    pub fn reset(&mut self) {
        self.cancel();
        self.clear_result();
        if let Some(data) = self.table.take() {
            rayon::spawn(move || drop(data));
        }
        self.open = false;
        self.request = None;
        self.status.clear();
    }
    fn start(
        &mut self,
        ctx: &egui::Context,
        status: &str,
        work: impl FnOnce(&Arc<AtomicBool>) -> Result<Reply, String> + Send + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("drive-test".into())
            .spawn(move || {
                let _ = tx.send(work(&flag));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(Job { rx, cancel });
                self.status = status.into();
            }
            Err(e) => self.status = e.to_string(),
        }
    }
    fn load(&mut self, ctx: &egui::Context) {
        self.clear_result();
        self.start(ctx, "Choose a field log…", |cancel| {
            #[cfg(test)]
            let file = crate::shared_config::TEST_STORAGE
                .get()
                .and_then(|p| p.parent())
                .map(|dir| dir.join("drive.csv"));
            #[cfg(not(test))]
            let file = pollster::block_on(
                rfd::AsyncFileDialog::new()
                    .add_filter("Field log", &["csv", "gpx"])
                    .pick_file(),
            )
            .map(|file| file.path().to_path_buf());
            Ok(Reply::Table(
                file.map(|f| Table::load(&f, cancel).map(Arc::new))
                    .transpose()?,
            ))
        });
    }
}
impl RidgeCastApp {
    fn compare_field(&mut self, ctx: &egui::Context, fallback: Option<u32>) {
        let state = &mut self.field_log;
        let (Some(table), Some(mut request)) = (state.table.clone(), state.request) else {
            return;
        };
        state.clear_result();
        request.fallback_source = fallback;
        let mesh = self.mesh.graph_edit_snapshot();
        let stamp = Stamp {
            epoch: self.network_document.epoch,
            revision: self.network_document.authored_revision(),
            topology: self.mesh.topology_revision(),
            frequency: self.mesh.frequency_mhz,
            receiver: self.coverage_settings.test_node.clone(),
            clutter: self.land_cover_config.clone(),
            propagation: self.radio_settings.propagation_settings.clone(),
        };
        let receiver = stamp.receiver.resolve(None);
        let terrain = self.terrain_manager.clone();
        let land = self.land_cover_manager.clone();
        let clutter = stamp.clutter.clone();
        let propagation = stamp.propagation.clone();
        state.stamp = Some(stamp);
        state.start(
            ctx,
            "Comparing logged samples against cached paths…",
            move |cancel| {
                Sources {
                    mesh: &mesh,
                    receiver,
                    terrain: &terrain,
                    land: &land,
                    clutter: &clutter,
                    propagation: &propagation,
                }
                .analyze(&table, request, cancel)
                .map(Arc::new)
                .map(Reply::Compared)
            },
        );
    }
    fn prepare_correction(&mut self, ctx: &egui::Context, index: usize) {
        let Some(item) = self
            .field_log
            .report
            .as_ref()
            .and_then(|r| r.systems.get(index))
        else {
            return;
        };
        let Ok(value) = item.proposed() else { return };
        let id = item.id.clone();
        let mut systems = self.mesh.systems.clone();
        self.field_log
            .start(ctx, "Preparing system correction…", move |cancel| {
                if cancel.load(Ordering::Acquire) {
                    return Err("Canceled".into());
                }
                let sys = Arc::make_mut(&mut systems)
                    .get_mut(&id)
                    .ok_or("System unavailable.")?;
                sys.calibration = Some(value);
                Ok(Reply::Prepared(systems))
            });
    }
    pub(super) fn poll_field_log(&mut self, ctx: &egui::Context) {
        if self
            .field_log
            .stamp
            .as_ref()
            .is_some_and(|s| !s.current(self))
        {
            self.field_log.cancel();
            self.field_log.clear_result();
            self.field_log.status = "Network or settings changed. Compare again.".into();
        }
        let state = &mut self.field_log;
        let Some(job) = &state.job else { return };
        let result = match job.rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Err("Drive-test worker stopped.".into()),
            Ok(reply) => reply,
        };
        let canceled = job.cancel.load(Ordering::Acquire);
        state.job = None;
        if canceled {
            rayon::spawn(move || drop(result));
            return;
        }
        match result {
            Ok(Reply::Table(Some(table))) => {
                let mapping = Mapping::guess(&table);
                let metric = if mapping.rssi.is_none() && mapping.snr.is_some() {
                    Metric::Snr
                } else {
                    Metric::Rssi
                };
                state.request = Some(Request {
                    mapping,
                    metric,
                    fallback_source: None,
                    noise_floor_dbm: -120.,
                });
                if let Some(old) = state.table.replace(table) {
                    rayon::spawn(move || drop(old));
                }
                state.status = "Confirm the column assignments and receiver settings.".into();
            }
            Ok(Reply::Table(None)) => state.status = "No new file selected.".into(),
            Ok(Reply::Compared(report)) => {
                state.overlay = true;
                state.report = Some(report);
                state.status = "Comparison complete.".into();
            }
            Ok(Reply::Prepared(after)) => {
                self.flush_system_selection_edits();
                if !self.can_edit_shared_catalog()
                    || self.is_online_network()
                    || !self
                        .field_log
                        .stamp
                        .as_ref()
                        .is_some_and(|s| s.current(self))
                {
                    self.field_log.status =
                        "System changed or unavailable. Compare again locally.".into();
                    return;
                }
                let before = std::mem::replace(&mut self.mesh.systems, after.clone());
                self.mesh.mark_systems_changed();
                self.push_command(NetworkCommand::SystemsChanged { before, after });
                self.field_log.clear_result();
                self.field_log.status =
                    "Applied to this system. Compare again or use Undo to restore.".into();
                self.save_network();
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
            }
            Err(e) => state.status = e,
        }
    }
}
