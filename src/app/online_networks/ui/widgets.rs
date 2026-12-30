//! Buttons, labelled values and the dialog footer shared by the online-network forms.

use super::super::Access;
use super::{Action, TURN_OFF_OFFLINE};
use egui::{TextEdit, Ui};

pub(super) fn button(ui: &mut Ui, enabled: bool, label: &str, help: &str) -> bool {
    button_with_reason(ui, enabled, label, help, help)
}

pub(super) fn button_with_reason(
    ui: &mut Ui,
    enabled: bool,
    label: &str,
    help: &str,
    disabled: &str,
) -> bool {
    action_button(ui, enabled, egui::Button::new(label), help, disabled)
}

pub(in crate::app::online_networks) fn primary_button(
    ui: &mut Ui,
    enabled: bool,
    label: &str,
    help: &str,
    disabled: &str,
) -> bool {
    let button = egui::Button::new(label).fill(ui.visuals().selection.bg_fill);
    action_button(ui, enabled, button, help, disabled)
}

fn action_button(
    ui: &mut Ui,
    enabled: bool,
    button: egui::Button<'_>,
    help: &str,
    disabled: &str,
) -> bool {
    ui.add_enabled(enabled, button)
        .on_hover_text(help)
        .on_disabled_hover_text(disabled)
        .clicked()
}

pub(super) fn work_online_button(ui: &mut Ui) -> bool {
    button(ui, true, "Turn Off Work Offline", TURN_OFF_OFFLINE)
}

pub(super) fn labeled_value(ui: &mut Ui, name: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.weak(name);
        ui.label(value);
    });
}

pub(super) fn network_identity(ui: &mut Ui, title: &str, host: &str, role: Access) {
    labeled_value(ui, "Network", title);
    labeled_value(ui, "Host", host);
    labeled_value(ui, "Access", role.label());
}

pub(super) fn secret_field(
    ui: &mut Ui,
    text: &mut String,
    id: &'static str,
    hint: &str,
    limit: usize,
    help: &str,
) -> bool {
    let mut output = TextEdit::singleline(text)
        .id(egui::Id::new(id))
        .password(true)
        .char_limit(limit)
        .desired_width(ui.available_width())
        .hint_text(hint)
        .show(ui);
    // The password flag masks painting, while egui otherwise keeps plaintext
    // history in its widget state. Release that history on every frame.
    output.state.clear_undoer();
    output.state.store(ui.ctx(), output.response.id);
    let response = output.response.response;
    let changed = response.changed();
    response
        .on_hover_text(help)
        .on_disabled_hover_text("Wait for the current online network operation to finish.");
    changed
}

pub(super) fn online_controls_blocked(busy: bool, online_permitted: bool) -> Option<&'static str> {
    if busy {
        Some("Wait for the current operation to finish.")
    } else if !online_permitted {
        Some("Choose Turn Off Work Offline to contact the host.")
    } else {
        None
    }
}

pub(super) struct DialogFooter<'a> {
    pub(super) progress: Option<&'static str>,
    pub(super) status: Option<&'a str>,
    pub(super) close: Option<(&'static str, bool)>,
    pub(super) confirm_close: bool,
}

impl DialogFooter<'_> {
    pub(super) fn show(self, ui: &mut Ui) -> Option<Action> {
        ui.separator();
        if let Some(progress) = self.progress {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(progress);
            });
        }
        if let Some(status) = self.status {
            ui.label(status);
        }
        if self.confirm_close {
            ui.label("Closing without copying hides the new link. It remains active and you can revoke it later.");
        }
        ui.horizontal_wrapped(|ui| {
            if button(
                ui,
                true,
                "Online Network Help",
                "Open the guide for admin files, invitations, and shared saves.",
            ) {
                crate::app::file_commands::spawn_open_documentation(
                    "docs/how-to/share-an-online-network.md",
                );
            }
            let (label, enabled) = self.close?;
            if self.confirm_close {
                let keep_open = button(
                    ui,
                    true,
                    "Keep Dialog Open",
                    "Return to the invitation and keep its link available to copy.",
                );
                let close = button_with_reason(
                    ui,
                    enabled,
                    "Close Without Copying",
                    "Close this dialog and leave the link active. You can revoke it later.",
                    "Wait for the current operation to finish.",
                );
                return keep_open
                    .then_some(Action::KeepDialogOpen)
                    .or(close.then_some(Action::CloseWithoutCopying));
            } else if button_with_reason(
                ui,
                enabled,
                label,
                "Dismiss this dialog. Canceling an open keeps your current network.",
                "Wait for the current operation to finish.",
            ) {
                return Some(Action::Close);
            }
            None
        })
        .inner
    }
}
