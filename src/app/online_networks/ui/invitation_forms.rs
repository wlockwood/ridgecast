//! Invitation entry, the guide screen and invitation management.

use super::super::{Access, Invite, ShareLink};
use super::widgets::{
    button, button_with_reason, labeled_value, online_controls_blocked, primary_button,
    secret_field,
};
use super::{Action, Dialog, Screen};
use egui::{TextEdit, Ui};

pub(super) fn invitation_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    busy: bool,
    online_permitted: bool,
) -> Option<ShareLink> {
    if !busy {
        dialog.clipboard.poll(&mut dialog.secret);
    }
    ui.label("Paste the complete link from the person who invited you. Anyone with the link can use the access it grants.");
    ui.label(
        "RidgeCast saves the network and its invitation in a private working file for offline use.",
    );
    ui.label("Invitation link");
    let changed = crate::app::ui::enabled_group(ui,!busy,"Wait for the current online request to finish before changing the invitation.", |ui| {
        secret_field(
            ui,
            &mut dialog.secret,
            "ridgecast_online_guest_invitation",
            "Shared network link",
            2048,
            "Paste the complete invitation. RidgeCast hides the access token from people nearby.",
        )
    }).inner;
    if changed {
        dialog.clipboard.revision = dialog.clipboard.revision.wrapping_add(1);
        dialog.clipboard.message = None;
    }
    let paste_blocked = if busy {
        Some("Wait for the current operation to finish.")
    } else if dialog.clipboard.pending.is_some() {
        Some("Wait for RidgeCast to read the clipboard.")
    } else {
        None
    };
    if button_with_reason(
        ui,
        paste_blocked.is_none(),
        "Paste Invitation from Clipboard",
        "Read text from the clipboard once. Review the host before opening the network.",
        paste_blocked.unwrap_or_default(),
    ) {
        dialog.clipboard.request(ui.ctx());
    }
    if let Some(message) = dialog.clipboard.message {
        ui.label(message);
    }
    let link = ShareLink::parse(dialog.secret.trim()).ok();
    if let Some(link) = &link {
        labeled_value(ui, "Host", &format!("https://{}", link.host()));
    } else if !dialog.secret.trim().is_empty() {
        ui.label("Paste a complete RidgeCast invitation link, including its access token.");
    }
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        link.is_none()
            .then_some("Paste a complete RidgeCast invitation first.")
    });
    primary_button(
        ui,
        blocked.is_none(),
        "Open Network",
        "Connect to the host shown above. Check it against the address provided with your invitation.",
        blocked.unwrap_or_default(),
    )
    .then_some(link)
    .flatten()
}

pub(super) fn valid_publisher_token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn guide_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    blocked: Option<&str>,
    published: bool,
) -> Option<Action> {
    ui.heading("Online Networks");
    let disabled = blocked.unwrap_or_default();
    if button_with_reason(
        ui,
        blocked.is_none(),
        "Join a network",
        "Paste an invitation from someone who shares an online network.",
        disabled,
    ) {
        *dialog = Dialog::new(Screen::Paste);
        dialog.from_guide = true;
    }
    if button_with_reason(
        ui,
        blocked.is_none(),
        "Open a file",
        "Choose a local project, a private admin file, or an online working file saved on this computer.",
        disabled,
    ) {
        return Some(Action::OpenFile);
    }
    if button_with_reason(
        ui,
        blocked.is_none(),
        "Start a shared network",
        "Create an empty network on a RidgeCast host and save its private admin file.",
        disabled,
    ) {
        *dialog = Dialog::create_owner();
        dialog.from_guide = true;
    }
    let share_blocked = blocked.or(published.then_some(
        "The open project is already shared. Open a local project to publish a separate copy.",
    ));
    if button_with_reason(
        ui,
        share_blocked.is_none(),
        "Share the project I have open",
        "Publish a shared copy of your open local project after reviewing what the host receives.",
        share_blocked.unwrap_or_default(),
    ) {
        *dialog = Dialog::new(Screen::Publish);
        dialog.from_guide = true;
    }
    None
}

fn invitation_description(invite: &Invite) -> String {
    let role = match invite.access {
        Access::View => "View",
        Access::Edit => "Edit",
        access => access.label(),
    };
    // The host retains a unique, readable name for earlier clients.
    let generated = format!("{role} invitation ({})", invite.id);
    if invite.label == generated
        && let Some((short_id, _)) = invite.id.split_once('-')
    {
        format!("{role} invitation ({short_id})")
    } else {
        format!("{} · {role}", invite.label)
    }
}

pub(super) fn manage_invites_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    invites: Option<&[Invite]>,
    busy: bool,
    online_permitted: bool,
    access_blocked: Option<&str>,
) -> Option<Action> {
    let mut action = None;
    let blocked = access_blocked.or_else(|| online_controls_blocked(busy, online_permitted));
    let enabled = blocked.is_none();
    let disabled = blocked.unwrap_or_default();
    ui.label("Anyone with an invitation can use or forward it. Viewers can save a local copy.");
    if let Some(reason) = access_blocked {
        ui.label(reason);
    }
    ui.heading("New invitation");
    let awaiting_copy = dialog.has_uncopied_link();
    let create_disabled = blocked
        .or(awaiting_copy.then_some("Copy the new link before creating another invitation."));
    let create_reason = create_disabled.unwrap_or_default();
    ui.add_enabled_ui(create_disabled.is_none(), |ui| {
        ui.label("Invitation name (optional)");
        ui.add(
            TextEdit::singleline(&mut dialog.label)
                .char_limit(100)
                .hint_text("Invitation name (optional)"),
        )
        .on_hover_text("Name the recipient or purpose to find this invitation later. Leave it blank to use an automatic name.")
        .on_disabled_hover_text(create_reason);
        ui.horizontal_wrapped(|ui| {
            ui.label("Access");
            ui.radio_value(&mut dialog.access, Access::View, "View")
                .on_hover_text("Allow anyone holding the link to open and analyze the network and save a local copy.")
                .on_disabled_hover_text(create_reason);
            ui.radio_value(&mut dialog.access, Access::Edit, "Edit")
                .on_hover_text("Allow anyone holding the link to add, update, or delete shared sites.")
                .on_disabled_hover_text(create_reason);
            ui.label("Expires in");
            ui.add(crate::app::ui::drag_value(&mut dialog.days).range(1..=365).suffix(" days"))
                .on_hover_text("Choose how long the invitation grants its selected access.")
                .on_disabled_hover_text(create_reason);
        });
    });
    if !awaiting_copy
        && primary_button(
            ui,
            enabled,
            "Create Invitation",
            "Issue a separate link with the chosen access and lifetime. Copy it in this dialog before closing it.",
            disabled,
        )
    {
        action = Some(Action::CreateInvite);
    }
    if let Some((id, link)) = &dialog.invitation {
        if awaiting_copy {
            let name = invites
                .unwrap_or_default()
                .iter()
                .find(|invite| &invite.id == id);
            if let Some(invite) = name {
                ui.label(invitation_description(invite));
            }
            ui.label("Copy the new link before creating another invitation. RidgeCast only shows the full link here.");
        }
        let copy = if awaiting_copy {
            primary_button
        } else {
            button_with_reason
        };
        if copy(
            ui,
            !busy,
            "Copy New Link",
            "Copy the complete link to the clipboard. Share it only with the intended recipient.",
            "Wait for the current operation to finish.",
        ) {
            ui.ctx().copy_text(link.format_for_copy());
            dialog.link_copied = true;
            dialog.confirm_close = false;
        }
    }
    if dialog.link_copied && dialog.invitation.is_some() {
        ui.label("Link copied. The invitation list shows names, access, and expiration.");
    }
    ui.separator();
    ui.heading("Active invitations");
    if button_with_reason(
        ui,
        enabled,
        "Refresh Invitations",
        "Fetch the list of active invitations from the host.",
        disabled,
    ) {
        action = Some(Action::RefreshInvites);
    }
    match invites {
        Some([]) if !busy => {
            ui.label("No active invitations.");
        }
        None if !busy => {
            ui.label("The invitation list is unavailable.");
        }
        _ => {}
    }
    for invite in invites.unwrap_or_default() {
        ui.push_id(invite.id.as_str(), |ui| {
            let description = invitation_description(invite);
            ui.horizontal_top(|ui| {
                let expiry = crate::timestamp::format_utc(invite.expires_at);
                if button_with_reason(
                    ui,
                    enabled,
                    "Revoke",
                    "Review revocation for this invitation. People who saved a local copy keep it.",
                    disabled,
                ) {
                    dialog.confirm_unpublish = false;
                    dialog.confirm_revoke = Some(invite.id.clone());
                }
                ui.vertical(|ui| {
                    ui.label(format!("{description} · Expires {expiry}"))
                        .on_hover_text(format!("Invitation {} expires {expiry}.", invite.id));
                });
            });
            if dialog.confirm_revoke.as_deref() == Some(invite.id.as_str()) {
                ui.label(format!(
                    "Revoke {description}? This link will stop working. People who saved a local copy keep it.",
                ));
                ui.horizontal_wrapped(|ui| {
                    if button(ui, true, "Keep Invitation", "Cancel revocation and keep this link active.") {
                        dialog.confirm_revoke = None;
                    }
                    if button_with_reason(
                        ui,
                        enabled,
                        "Confirm Revoke",
                        "End access for this invitation. Other invitations and the admin file keep their access.",
                        disabled,
                    ) {
                        dialog.confirm_revoke = None;
                        action = Some(Action::Revoke(invite.id.clone()));
                    }
                });
            }
        });
    }
    ui.separator();
    ui.heading("Remove network");
    if dialog.confirm_unpublish {
        ui.label("Unpublishing removes the network from the host and ends access through every invitation and admin file.");
        if button_with_reason(
            ui,
            !busy,
            "Export Local Copy…",
            "Export the open network to a standalone file before unpublishing it.",
            "Wait for the current operation to finish.",
        ) {
            action = Some(Action::CopyLocal);
        }
        ui.horizontal_wrapped(|ui| {
            if button(ui, true, "Keep Published", "Cancel removal and keep existing links active.") {
                dialog.confirm_unpublish = false;
            }
            if button_with_reason(ui, enabled, "Unpublish Network",
                "Remove the shared network and its invitations from this host. Save a local copy first if you need the data.", disabled) {
                action = Some(Action::Unpublish);
            }
        });
    } else if button_with_reason(
        ui,
        enabled,
        "Unpublish…",
        "Review the effect of removing this shared network from the host.",
        disabled,
    ) {
        dialog.confirm_revoke = None;
        dialog.confirm_unpublish = true;
    }
    action
}
