//! Read-only version checks are independent of the working file save queue.

use super::{OnlineError, RidgeCastApp, Snapshot, working_session};
use crate::app::online_api::NetworkVersion;
use egui::{Context, Ui};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const MAX_RETRY: Duration = Duration::from_secs(8 * 60);

pub(super) struct Freshness {
    checked_at: Option<u64>,
    changed: bool,
    error: Option<OnlineError>,
    unsupported: bool,
    next_check: Instant,
    retry: Duration,
}

impl Freshness {
    pub(super) fn new(checked_at: Option<u64>) -> Self {
        let elapsed = checked_at
            .zip(working_session::unix_seconds())
            .map_or(Duration::ZERO, |(checked, now)| {
                Duration::from_secs(now.saturating_sub(checked))
            });
        Self {
            checked_at,
            changed: false,
            error: None,
            unsupported: false,
            next_check: Instant::now() + CHECK_INTERVAL.saturating_sub(elapsed),
            retry: CHECK_INTERVAL,
        }
    }

    pub(super) fn observe(&mut self, changed: bool) {
        self.changed = changed;
        self.checked_at = working_session::unix_seconds();
        self.error = None;
        self.retry = CHECK_INTERVAL;
        self.next_check = Instant::now() + CHECK_INTERVAL;
    }

    pub(super) fn reconnect(&mut self) {
        self.unsupported = false;
        self.error = None;
        self.retry = CHECK_INTERVAL;
        self.next_check = Instant::now();
    }

    fn fail(&mut self, error: OnlineError) {
        self.error = Some(error);
        self.next_check = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(MAX_RETRY);
    }
}

pub(super) struct PendingCheck {
    receiver: mpsc::Receiver<Result<Option<NetworkVersion>, OnlineError>>,
    epoch: u64,
    baseline: Arc<Snapshot>,
    scope: [u8; 32],
}

impl RidgeCastApp {
    pub(super) fn poll_online_freshness(&mut self, ctx: &Context) {
        // Let a foreground save or load install its baseline before using a
        // version read. An overlapping read can already contain our saved rows.
        if self.network_document.loading
            || self.network_document.transition.is_some()
            || self.online_networks.is_busy()
        {
            return;
        }
        let permitted = self.online_permitted();
        if let Some(in_flight) = &self.online_networks.freshness_check {
            let result = match in_flight.receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => Err(OnlineError::Transport),
                Err(mpsc::TryRecvError::Empty) => return,
            };
            let Some(in_flight) = self.online_networks.freshness_check.take() else {
                return;
            };
            if permitted
                && in_flight.epoch == self.network_document.epoch
                && let Some(active) = self.online_networks.active.as_mut()
                && Arc::ptr_eq(&in_flight.baseline, &active.file.snapshot)
                && active
                    .client
                    .as_ref()
                    .is_some_and(|client| client.receipt_scope() == in_flight.scope)
            {
                match result {
                    Ok(Some(version)) => active
                        .freshness
                        .observe(version.differs_from_snapshot(&active.file.snapshot)),
                    Ok(None) => active.freshness.unsupported = true,
                    Err(error) if error.is_access_denied() => self.online_failure(&error, true),
                    Err(error) => active.freshness.fail(error),
                }
            }
        }
        if !permitted {
            return;
        }
        let Some(active) = &mut self.online_networks.active else {
            return;
        };
        if active.revoked
            || active.freshness.unsupported
            || active.sync.retryable()
            || active.retry_at.is_some_and(|due| due > Instant::now())
        {
            return;
        }
        let Some(client) = active.client.clone() else {
            return;
        };
        let delay = active
            .freshness
            .next_check
            .saturating_duration_since(Instant::now());
        if !delay.is_zero() {
            ctx.request_repaint_after(delay);
            return;
        }
        let baseline = active.file.snapshot.clone();
        let id = baseline.id.clone();
        let scope = client.receipt_scope();
        // Rate-limit launches even when an overlapping upload supersedes this read.
        active.freshness.next_check = Instant::now() + CHECK_INTERVAL;
        let (sender, receiver) = mpsc::channel();
        self.online_networks.freshness_check = Some(PendingCheck {
            receiver,
            epoch: self.network_document.epoch,
            baseline,
            scope,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(client.version(&id));
            ctx.request_repaint();
        });
    }

    pub(super) fn online_refresh_blocker(&self) -> Option<&'static str> {
        let active = self.online_networks.active.as_ref()?;
        if !self.online_permitted() {
            Some("Turn off Work Offline to refresh the shared network.")
        } else if active.revoked || active.client.is_none() {
            Some("Connect with an active credential to refresh the shared network.")
        } else if self.online_networks.is_busy()
            || self.network_document.transition.is_some()
            || self.network_document.loading
        {
            Some("Wait for the current network operation to finish.")
        } else if active.file.sync_blocked {
            Some("Use Review Sync Conflict to compare your draft with the current host data.")
        } else if active.pending_shared {
            Some("Wait for your shared edits to upload before refreshing.")
        } else if self.node_edit.editing_node.is_some() || self.dragging_node.is_some() {
            Some("Finish editing the site before refreshing.")
        } else {
            None
        }
    }

    pub(super) fn online_freshness_ui(&mut self, ui: &mut Ui) {
        let Some(active) = &self.online_networks.active else {
            return;
        };
        let now = working_session::unix_seconds();
        let loaded = age_label(active.file.last_loaded_at, now);
        let checked = age_label(active.freshness.checked_at, now);
        let mut tooltip =
            format!("Host data last loaded {loaded}. Last successful host check {checked}.");
        if active.freshness.unsupported {
            tooltip.push_str(" This host uses manual refresh.");
        }
        if let Some(error) = &active.freshness.error {
            tooltip.push_str(&format!(" Latest check failed. {error}"));
        }
        ui.small(format!("Host data loaded {loaded}"))
            .on_hover_text(tooltip);
        if active.freshness.changed && !active.revoked {
            let blocked = self.online_refresh_blocker();
            if ui
                .add_enabled(
                    blocked.is_none(),
                    egui::Button::new("Host has changes · Refresh"),
                )
                .on_hover_text("Load the host’s current shared sites and settings.")
                .on_disabled_hover_text(blocked.unwrap_or_default())
                .clicked()
            {
                self.request_online_refresh(ui.ctx());
            }
        }
    }
}

fn age_label(timestamp: Option<u64>, now: Option<u64>) -> String {
    let Some(elapsed) = timestamp.zip(now).map(|(at, now)| now.saturating_sub(at)) else {
        return "at an unknown time".into();
    };
    match elapsed {
        0..=59 => "less than a minute ago".into(),
        60..=3599 => format!("{} min ago", elapsed / 60),
        3600..=86_399 => format!("{} h ago", elapsed / 3600),
        _ => format!("{} d ago", elapsed / 86_400),
    }
}
