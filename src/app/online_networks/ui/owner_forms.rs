//! Owner, publisher and reconnect forms.

use super::super::{Access, OnlineClient, OwnerFile};
use super::invitation_forms::valid_publisher_token;
use super::publish_preview::{MAX_ATTRIBUTE_NAME_UNITS, PreviewState};
use super::widgets::{
    labeled_value, network_identity, online_controls_blocked, primary_button, secret_field,
};
use super::{ADMIN_FILE_WARNING, Action, Dialog, Screen};
use crate::app::online_api::MAX_NODES;
use egui::{TextEdit, Ui};
use std::collections::BTreeSet;

pub(super) fn recover_access(access: Access) -> &'static str {
    match access {
        Access::Admin => "Ask the host operator to check the private admin file’s access.",
        Access::Publisher => "Use Reconnect as Publisher… in the status bar.",
        Access::View | Access::Edit => {
            "Ask the sender for a new invitation, then use File → Open Shared Network…"
        }
    }
}

fn publisher_credentials(
    ui: &mut Ui,
    dialog: &mut Dialog,
    remembered: Option<&OnlineClient>,
) -> Option<String> {
    if dialog.owner.is_none() {
        ui.label("Host address");
        ui.add(
            TextEdit::singleline(&mut dialog.host)
                .char_limit(512)
                .desired_width(ui.available_width())
                .hint_text("https://your-host.example.org"),
        )
        .on_hover_text("Enter the HTTPS address supplied by the host operator. RidgeCast uses a saved publisher token only for this exact address, including its port.")
        .on_disabled_hover_text("Wait for the current operation to finish.");
    }
    let origin = OnlineClient::publisher_origin(&dialog.host).ok();
    let connected = dialog.secret.is_empty()
        && remembered.is_some_and(|client| origin.as_deref() == Some(client.origin()));
    if let Some(host) = &origin {
        labeled_value(ui, "Host", host);
    }
    labeled_value(
        ui,
        "Access",
        if connected {
            "Connected as publisher"
        } else {
            Access::Publisher.label()
        },
    );
    ui.label("Publisher token");
    secret_field(
        ui,
        &mut dialog.secret,
        "ridgecast_online_publisher_secret",
        if connected {
            "Different publisher token (optional)"
        } else {
            "Leave blank to use a saved token"
        },
        80,
        "Paste the host’s token for first use or to replace it. It grants management of every network on that host. After the host accepts it, RidgeCast saves it in your system credential store.",
    );
    origin
}

pub(super) fn owner_connect_form(
    ui: &mut Ui,
    file: &OwnerFile,
    busy: bool,
    online_permitted: bool,
) -> bool {
    ui.heading("Open Online Network");
    network_identity(ui, file.title(), file.origin(), Access::Admin);
    ui.label(ADMIN_FILE_WARNING);
    let blocked = online_controls_blocked(busy, online_permitted);
    primary_button(
        ui,
        blocked.is_none(),
        "Connect",
        "Send this file's admin token to the HTTPS host shown above and open the network as its administrator.",
        blocked.unwrap_or_default(),
    )
}

pub(super) fn create_owner_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    remembered: Option<&OnlineClient>,
    busy: bool,
    online_permitted: bool,
) -> Option<Action> {
    let retry = dialog.owner.is_some();
    ui.heading(if retry {
        "Retry Online Network Creation"
    } else {
        "New Online Network"
    });
    if retry {
        ui.label("The host did not open this pending network with its admin file. Retry with the host’s publisher token to check the same network.");
    }
    let origin = ui
        .add_enabled_ui(!busy, |ui| {
            let credentials = publisher_credentials(ui, dialog, remembered);
            if retry {
                ui.label(format!("Network  {}", dialog.title));
            } else {
                ui.label("Network name");
                ui.add(
                    TextEdit::singleline(&mut dialog.title)
                        .char_limit(160)
                        .desired_width(ui.available_width())
                        .hint_text("Network name"),
                )
                .on_hover_text("This name appears when people open the network or an invitation.")
                .on_disabled_hover_text("Wait for the current operation to finish.");
            }
            credentials
        })
        .inner;
    ui.label("The private admin file lets you edit shared settings, manage invitations, or remove this network without the host’s publisher token. Every copy grants the same access.");
    ui.label(ADMIN_FILE_WARNING);
    ui.label("RidgeCast stores the admin key in plain text in that file.");
    if !retry {
        ui.label(
            "Choose where to save the admin file. RidgeCast creates the network after saving it.",
        );
    }
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        if origin.is_none() {
            Some("Enter a valid HTTPS host address.")
        } else if !dialog.secret.is_empty() && !valid_publisher_token(&dialog.secret) {
            Some("Enter the host's 64-character lowercase hexadecimal publisher token.")
        } else if dialog.title.trim().is_empty() {
            Some("Enter a name for the online network.")
        } else if dialog.title.trim().encode_utf16().count() > MAX_ATTRIBUTE_NAME_UNITS {
            Some("Shorten the online network name.")
        } else {
            None
        }
    });
    if let Some(reason) = blocked.filter(|_| !busy) {
        ui.label(reason);
    }
    if primary_button(
        ui,
        blocked.is_none(),
        if retry {
            "Retry Creation"
        } else {
            "Save Admin File…"
        },
        if retry {
            "Retry the same network on the displayed host using your saved admin file. Anyone holding the file can manage this network."
        } else {
            "Choose a private location for the admin file. RidgeCast saves it before creating the empty network. Anyone holding the file can edit the network, manage invitations, or unpublish it."
        },
        blocked.unwrap_or_default(),
    ) {
        origin.map(Action::CreateOwner)
    } else {
        None
    }
}

fn publish_fields(ui: &mut Ui, preview: Option<&PreviewState>, included: &mut BTreeSet<String>) {
    let preview = match preview {
        Some(PreviewState::Ready(preview)) => preview,
        Some(PreviewState::Failed) => {
            ui.label("The field review stopped. Reopen Publish Local Network to try again.");
            return;
        }
        _ => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reviewing custom site fields…");
            });
            return;
        }
    };
    if preview.too_many_nodes {
        ui.label(format!("Online networks support up to {MAX_NODES} sites. Open a smaller local network to publish."));
        return;
    }
    if preview.unmaterialized_builtin {
        ui.label("The shared copy includes built-in radio systems assigned to older sites. Calculated results for those sites may change.");
    }
    if preview.missing_target {
        ui.label(
            "Antennas with missing aiming targets use their stored bearings in the shared copy.",
        );
    }
    if preview.fields.is_empty() {
        if !preview.fields_omitted {
            ui.label("No custom site fields to share.");
        }
    } else {
        ui.label(format!(
            "{} of {} custom fields selected. Unchecked fields stay in the local network.",
            included.len(),
            preview.fields.len()
        ));
        egui::ScrollArea::vertical()
            .id_salt("online_publish_field_list")
            .max_height(160.0)
            .show(ui, |ui| {
                for (key, count) in &preview.fields {
                    let mut share = included.contains(key);
                    let field = key.escape_debug();
                    let sites = if *count == 1 { "site" } else { "sites" };
                    if ui.checkbox(&mut share, format!("{field} · {count} {sites}"))
                        .on_hover_text("Include this field's values in the shared copy. Anyone with a view or edit invitation can read them.")
                        .on_disabled_hover_text("Wait for the current operation to finish before changing which fields are shared.")
                        .changed()
                    {
                        if share {
                            included.insert(key.clone());
                        } else {
                            included.remove(key);
                        }
                    }
                }
            });
    }
    if preview.fields_omitted {
        ui.label(
            "Fields beyond the review limit or with unsupported names stay in the local network.",
        );
    }
}

pub(super) fn publisher_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    remembered: Option<&OnlineClient>,
    busy: bool,
    online_permitted: bool,
) -> Option<Action> {
    let publish = dialog.screen == Screen::Publish;
    ui.heading(if publish {
        "Publish Local Network"
    } else {
        "Manage Published Networks"
    });
    if publish {
        ui.label("Create a shared copy of the network you have open. Your local network and its file stay as they are.");
    }
    ui.label("Use the HTTPS address supplied by your host operator. Paste its publisher token the first time or when it changes.");
    let valid_host = crate::app::ui::enabled_group(ui,!busy,"Wait for the current online request to finish before editing these settings.", |ui| {
        let origin = publisher_credentials(ui, dialog, remembered);
        if publish {
            ui.label("Network name");
            ui.add(TextEdit::singleline(&mut dialog.title).char_limit(160)
                .desired_width(ui.available_width()).hint_text("Network name"))
                .on_hover_text("This name appears when a recipient opens the invitation.")
                .on_disabled_hover_text("Wait for the current operation to finish.");
            ui.label("Shares exact coordinates, inactive and hidden sites, radio systems, and groups. The host operator and its provider can access this data. Coverage, terrain, and overlays stay local.");
            publish_fields(ui, dialog.preview.as_ref().map(|(_, state)| state), &mut dialog.included_fields);
            ui.checkbox(&mut dialog.publish_admin, "Create a private admin file")
                .on_hover_text("Give the file holder administration of this copy, including invitations and removal. The publisher still manages this host. Keep the file private.")
                .on_disabled_hover_text("Wait for the current online operation to finish.");
            if dialog.publish_admin {
                ui.label(ADMIN_FILE_WARNING);
            }
        }
        origin.is_some()
    }).inner;
    let disabled = online_controls_blocked(busy, online_permitted).or_else(|| {
        if !valid_host {
            Some("Enter a valid HTTPS host address.")
        } else if !dialog.secret.is_empty() && !valid_publisher_token(&dialog.secret) {
            Some("Enter the host's 64-character lowercase hexadecimal publisher token.")
        } else if publish && dialog.title.trim().is_empty() {
            Some("Enter a name for the shared network.")
        } else if publish && dialog.title.trim().encode_utf16().count() > MAX_ATTRIBUTE_NAME_UNITS {
            Some("Shorten the shared network name.")
        } else if publish {
            match dialog.preview.as_ref().map(|(_, state)| state) {
                Some(PreviewState::Ready(preview)) if !preview.too_many_nodes => None,
                Some(PreviewState::Ready(_)) => Some("This network exceeds the shared site limit."),
                Some(PreviewState::Failed) => {
                    Some("Reopen Publish Local Network to prepare the field review.")
                }
                _ => Some("Wait for the custom field review to finish."),
            }
        } else {
            None
        }
    });
    let help = if publish && dialog.publish_admin {
        "Choose where to save the private admin file. RidgeCast saves it before creating the network and uploading the reviewed sites."
    } else if publish {
        "Upload the reviewed data to the host shown here. Your local network stays open."
    } else {
        "List the networks you can manage on this host. With the token field blank, RidgeCast uses the token saved for this host."
    };
    if let Some(reason) = disabled {
        ui.weak(reason);
    }
    if !primary_button(
        ui,
        disabled.is_none(),
        match (publish, dialog.publish_admin) {
            (true, true) => "Save Admin File & Publish…",
            (true, false) => "Publish",
            (false, _) => "Connect",
        },
        help,
        disabled.unwrap_or(help),
    ) {
        return None;
    }
    match (publish, dialog.publish_admin) {
        (true, true) => OnlineClient::publisher_origin(&dialog.host)
            .ok()
            .map(Action::PublishWithAdmin),
        (true, false) => Some(Action::Publish),
        (false, _) => Some(Action::Connect),
    }
}

pub(super) fn reconnect_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    title: &str,
    host: &str,
    busy: bool,
    online_permitted: bool,
) -> Option<Action> {
    ui.heading("Reconnect as Publisher");
    network_identity(ui, title, host, Access::Publisher);
    ui.label("Reconnect this working file and pick up any edits waiting to sync.");
    ui.label("Publisher token");
    crate::app::ui::enabled_group(
        ui,
        !busy,
        "Wait for the current online request to finish before editing these settings.",
        |ui| {
            secret_field(
                ui,
                &mut dialog.secret,
                "ridgecast_online_reconnect_secret",
                "Leave blank to use the saved token",
                80,
                "Use the token RidgeCast saved for this exact host. Paste the current token if the host operator replaced it.",
            );
        },
    );
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        (!dialog.secret.is_empty() && !valid_publisher_token(&dialog.secret))
            .then_some("Enter the host's 64-character lowercase hexadecimal publisher token.")
    });
    primary_button(ui, blocked.is_none(), "Reconnect", "Verify publisher access to the network shown here and return to your current working file.", blocked.unwrap_or_default())
        .then_some(Action::ReconnectPublisher)
}
