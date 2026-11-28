use std::sync::mpsc;
use std::time::Duration;

use eframe::egui;
use zeroize::Zeroizing;

use crate::app::geojson_link::sink::{DEFAULT_ORIGIN, SinkOrigin};

enum Outcome {
    Saved(String),
    Shortened(String),
}

pub(super) struct ShortLinkPanel {
    saved_origin: String,
    origin: String,
    token: Zeroizing<String>,
    pending: Option<mpsc::Receiver<Result<Outcome, String>>>,
    status: Option<Result<&'static str, String>>,
    short_url: Option<String>,
}

impl ShortLinkPanel {
    pub(super) fn new(saved_origin: Option<&str>) -> Self {
        let saved_origin = saved_origin
            .and_then(|origin| SinkOrigin::parse(origin).ok())
            .map_or_else(|| DEFAULT_ORIGIN.to_owned(), |origin| origin.name());
        Self {
            origin: saved_origin.clone(),
            saved_origin,
            token: Zeroizing::default(),
            pending: None,
            status: None,
            short_url: None,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn forget_map(&mut self) {
        self.short_url = None;
        self.status = None;
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) -> Option<String> {
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err(
                "The short-link worker stopped. Check the Sink dashboard before trying again."
                    .into(),
            ),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return None;
            }
        };
        self.pending = None;
        match result {
            Ok(Outcome::Saved(origin)) => {
                self.origin = origin.clone();
                self.saved_origin = origin.clone();
                self.status = Some(Ok("Short-link settings saved."));
                Some(origin)
            }
            Ok(Outcome::Shortened(url)) => {
                self.short_url = Some(url);
                None
            }
            Err(message) => {
                self.status = Some(Err(message));
                None
            }
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        run: impl FnOnce() -> Result<Outcome, String> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run());
            ctx.request_repaint();
        });
        self.pending = Some(rx);
        self.status = None;
    }

    fn token_id() -> egui::Id {
        egui::Id::new("ridgecast-sink-create-token")
    }

    fn clear_token_undo(ctx: &egui::Context) {
        if let Some(mut state) = egui::text_edit::TextEditState::load(ctx, Self::token_id()) {
            state.clear_undoer();
            state.store(ctx, Self::token_id());
        }
    }

    pub(super) fn clear_draft(&mut self, ctx: &egui::Context) {
        self.token = Zeroizing::default();
        Self::clear_token_undo(ctx);
    }

    fn settings_edited(&self) -> bool {
        self.origin.trim() != self.saved_origin || !self.token.is_empty()
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, full_url: Option<&str>, exporting: bool) {
        let busy = self.busy();
        let settings_disabled = "Wait for the current export or short-link operation to finish.";
        let header = egui::CollapsingHeader::new("Short-link settings").show(ui, |ui| {
            ui.add_enabled_ui(!busy && !exporting, |ui| {
                ui.label("Sink server");
                ui.add(egui::TextEdit::singleline(&mut self.origin).char_limit(512))
                    .on_hover_text("Choose the HTTPS server that will store the full map URL. The default is https://go.ridgecast.org. Each server has its own saved token.")
                    .on_disabled_hover_text(settings_disabled);
                ui.label("Application Links create token");
                ui.add(egui::TextEdit::singleline(&mut *self.token)
                    .id(Self::token_id())
                    .password(true)
                    .char_limit(2560)
                    .hint_text("Enter or replace token"))
                    .on_hover_text("Paste an Application Links create token from the Sink dashboard. Saving replaces this server’s token in your OS credential store. Leave the field blank to keep its saved token.")
                    .on_disabled_hover_text(settings_disabled);
                // Password text edits still have an undo buffer. Erase it each frame.
                Self::clear_token_undo(ui.ctx());
                if ui.add_enabled(self.settings_edited(), egui::Button::new("Save short-link settings"))
                    .on_hover_text("Use this server for future exports. A filled token field saves or replaces its local credential. The credential stays available after restarting RidgeCast.")
                    .on_disabled_hover_text(if busy || exporting { settings_disabled } else { "Change the server or enter a token to save." })
                    .clicked()
                {
                    match SinkOrigin::parse(&self.origin) {
                        Ok(origin) => {
                            let token = std::mem::take(&mut self.token);
                            self.short_url = None;
                            self.start(ui.ctx(), move || {
                                if !token.is_empty() {
                                    origin.save_token(token.trim())?;
                                }
                                Ok(Outcome::Saved(origin.name()))
                            });
                        }
                        Err(message) => self.status = Some(Err(message)),
                    }
                }
            });
        });
        header.header_response.on_hover_text(
            "Choose where to shorten geojson.io links and manage the local create token for that server.",
        );

        if let Some(full_url) = full_url {
            if self.short_url.is_none() {
                ui.label(format!(
                    "Shortening sends the full map URL to {}.",
                    self.saved_origin
                ));
            }
            let unavailable = if busy || self.busy() || exporting {
                Some("Wait for the current operation to finish.")
            } else if self.settings_edited() {
                Some("Save the short-link settings first.")
            } else if self.short_url.is_some() {
                Some("A short link for this map is ready to copy.")
            } else {
                None
            };
            if ui.add_enabled(unavailable.is_none(), egui::Button::new("Create short link"))
                .on_hover_text(format!("Send the full geojson.io link, including its map data, to {} to create a short link.", self.saved_origin))
                .on_disabled_hover_text(unavailable.unwrap_or_default())
                .clicked()
            {
                let url = full_url.to_owned();
                let server = self.saved_origin.clone();
                self.start(ui.ctx(), move || {
                    SinkOrigin::parse(&server)?.shorten(&url).map(Outcome::Shortened)
                });
            }
        }

        if self.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Working on short-link request…");
            });
        }
        if let Some(url) = &self.short_url {
            ui.horizontal_wrapped(|ui| {
                ui.label(url);
                if ui
                    .button("Copy short link")
                    .on_hover_text("Copy the short URL to share. It opens the exported map in geojson.io, and recipients can follow it without your create token.")
                    .clicked()
                {
                    ui.ctx().copy_text(url.clone());
                    self.status = Some(Ok("Copied short link."));
                }
            });
        }
        match &self.status {
            Some(Ok(message)) => {
                ui.label(*message);
            }
            Some(Err(message)) => {
                ui.colored_label(ui.visuals().error_fg_color, message);
            }
            None => {}
        }
    }
}
