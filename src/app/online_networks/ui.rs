use super::{
    Access, Invite, Job, NetworkSummary, OnlineClient, OnlineError, OnlineTarget, OwnerFile, Reply,
    RidgeCastApp, ShareLink, SharedData,
};
use crate::app::network_document::DocumentTransition;
use crate::app::online_api::MAX_NODES;
use crate::graph::models::SystemProfile;
use crate::graph::routing::MeshNetwork;
use egui::{Context, TextEdit, Ui};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use zeroize::Zeroizing;

const MAX_ATTRIBUTE_FIELDS: usize = 128;
const MAX_ATTRIBUTE_NAME_UNITS: usize = 256;
const ADMIN_FILE_WARNING: &str = "Anyone with this file can administer this network. Keep it private. Use view or edit links to share the network.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Paste,
    Opening,
    OpeningOwner,
    CreateOwner,
    ConnectOwner,
    Publish,
    Connect,
    Published,
    Share,
    Revoked,
    Unpublished,
}

impl Screen {
    fn access_ended(self) -> bool {
        matches!(self, Self::Revoked | Self::Unpublished)
    }
}

enum PreviewState {
    Pending(mpsc::Receiver<PublishPreview>),
    Ready(PublishPreview),
    Failed,
}

#[derive(Default)]
struct PublishPreview {
    fields: Vec<(String, usize)>,
    fields_omitted: bool,
    too_many_nodes: bool,
    missing_target: bool,
    unmaterialized_builtin: bool,
}

impl PublishPreview {
    fn collect(mesh: &MeshNetwork) -> Self {
        if mesh.node_count() > MAX_NODES {
            return Self {
                too_many_nodes: true,
                ..Self::default()
            };
        }
        let mut fields = BTreeMap::<&str, usize>::new();
        let target_missing = |id| mesh.get_node(id).is_none();
        let mut preview = Self {
            missing_target: mesh
                .systems
                .values()
                .any(|system| system.antenna_azimuth_target_id.is_some_and(target_missing)),
            ..Self::default()
        };
        for node in mesh.nodes() {
            preview.missing_target |= node.antenna_azimuth_target_id.is_some_and(target_missing);
            preview.unmaterialized_builtin |= node.system_id.as_ref().is_some_and(|id| {
                !mesh.systems.contains_key(id) && SystemProfile::builtin_by_id(id).is_some()
            });
            for key in node.attributes.keys() {
                if let Some(count) = fields.get_mut(key.as_str()) {
                    *count += 1;
                } else if fields.len() == MAX_ATTRIBUTE_FIELDS
                    || key
                        .encode_utf16()
                        .take(MAX_ATTRIBUTE_NAME_UNITS + 1)
                        .count()
                        > MAX_ATTRIBUTE_NAME_UNITS
                    || key.trim().is_empty()
                {
                    preview.fields_omitted = true;
                } else {
                    fields.insert(key, 1);
                }
            }
        }
        preview.fields = fields
            .into_iter()
            .map(|(key, count)| (key.to_owned(), count))
            .collect();
        preview
    }
}

pub(super) struct Dialog {
    screen: Screen,
    host: String,
    secret: Zeroizing<String>,
    title: String,
    owner: Option<(OwnerFile, PathBuf)>,
    included_fields: BTreeSet<String>,
    preview: Option<((u64, u64), PreviewState)>,
    submitting_secret: Option<Arc<AtomicBool>>,
    label: String,
    access: Access,
    days: u16,
    invitation: Option<(String, ShareLink)>,
    link_copied: bool,
    confirm_close: bool,
    confirm_unpublish: bool,
    confirm_revoke: Option<String>,
}

impl Dialog {
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            host: String::new(),
            secret: Zeroizing::default(),
            title: String::new(),
            owner: None,
            included_fields: BTreeSet::new(),
            preview: None,
            submitting_secret: None,
            label: String::new(),
            access: Access::View,
            days: 7,
            invitation: None,
            link_copied: false,
            confirm_close: false,
            confirm_unpublish: false,
            confirm_revoke: None,
        }
    }

    pub(super) fn opening() -> Self {
        Self::new(Screen::Opening)
    }

    pub(super) fn opening_owner() -> Self {
        Self::new(Screen::OpeningOwner)
    }

    pub(super) fn create_owner() -> Self {
        Self::new(Screen::CreateOwner)
    }

    pub(super) fn owner_file(file: OwnerFile, path: PathBuf) -> Self {
        let mut dialog = Self::new(Screen::ConnectOwner);
        dialog.owner = Some((file, path));
        dialog
    }

    pub(super) fn resume_owner_file(file: OwnerFile, path: PathBuf) -> Self {
        let mut dialog = Self::create_owner();
        dialog.host = file.origin().to_owned();
        dialog.title = file.title().to_owned();
        dialog.owner = Some((file, path));
        dialog
    }

    pub(super) fn published() -> Self {
        Self::new(Screen::Published)
    }

    pub(super) fn revoked() -> Self {
        Self::new(Screen::Revoked)
    }

    pub(super) fn unpublished() -> Self {
        Self::new(Screen::Unpublished)
    }

    fn discard_sent_secret(&mut self, busy: bool) {
        if let Some(submitted) = &self.submitting_secret {
            let sent = submitted.load(Ordering::Acquire);
            if sent {
                self.secret = Zeroizing::default();
            }
            if sent || !busy {
                self.submitting_secret = None;
            }
        }
    }

    pub(super) fn set_invitation(&mut self, id: String, link: ShareLink) {
        self.invitation = Some((id, link));
        self.link_copied = false;
        self.confirm_close = false;
    }

    fn has_uncopied_link(&self) -> bool {
        self.invitation.is_some() && !self.link_copied
    }

    pub(super) fn clear_invitation(&mut self, id: &str) {
        if self
            .invitation
            .as_ref()
            .is_some_and(|(issued, _)| issued == id)
        {
            self.invitation = None;
            self.link_copied = false;
            self.confirm_close = false;
        }
    }
}

fn filter_publish_attributes(data: &mut SharedData, included: &BTreeSet<String>) {
    for node in &mut data.nodes {
        node.attributes.retain(|key, _| included.contains(key));
    }
}

enum Action {
    Open(ShareLink),
    OpenPublished(String),
    ConnectOwner,
    CreateOwner(String),
    Publish,
    Connect,
    CreateInvite,
    RefreshInvites,
    Revoke(String),
    Unpublish,
    CloseRevoked,
    CopyLocal,
    Close,
    CloseWithoutCopying,
    KeepDialogOpen,
}

fn button(ui: &mut Ui, enabled: bool, label: &str, help: &str) -> bool {
    button_with_reason(ui, enabled, label, help, help)
}

fn button_with_reason(ui: &mut Ui, enabled: bool, label: &str, help: &str, disabled: &str) -> bool {
    ui.add_enabled(enabled, egui::Button::new(label))
        .on_hover_text(help)
        .on_disabled_hover_text(disabled)
        .clicked()
}

fn secret_field(
    ui: &mut Ui,
    text: &mut String,
    id: &'static str,
    hint: &str,
    limit: usize,
    help: &str,
) {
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
    output
        .response
        .response
        .on_hover_text(help)
        .on_disabled_hover_text("Wait for the current online network operation to finish.");
}

fn invitation_form(
    ui: &mut Ui,
    secret: &mut String,
    busy: bool,
    online_permitted: bool,
) -> Option<ShareLink> {
    ui.label("Paste the complete link from the person who invited you. Anyone with the link can use the access it grants.");
    ui.label("Invitation link");
    ui.add_enabled_ui(!busy, |ui| {
        secret_field(
            ui,
            secret,
            "ridgecast_online_guest_invitation",
            "Shared network link",
            2048,
            "Paste the complete invitation. RidgeCast hides the access token from people nearby.",
        )
    });
    let link = ShareLink::parse(secret.trim()).ok();
    if let Some(link) = &link {
        ui.label(format!("Host  {}", link.host()));
    } else if !secret.is_empty() {
        ui.label("This is not a complete RidgeCast invitation link.");
    }
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        link.is_none()
            .then_some("Paste a complete RidgeCast invitation first.")
    });
    button_with_reason(
        ui,
        blocked.is_none(),
        "Open Network",
        "Connect to the host shown above. Check it against the address provided with your invitation.",
        blocked.unwrap_or_default(),
    )
    .then_some(link)
    .flatten()
}

fn role_label(access: Access) -> &'static str {
    match access {
        Access::View => "Can view",
        Access::Edit => "Can edit",
        Access::Admin => "Administrator",
        Access::Publisher => "Publisher",
    }
}

fn matching_publisher<'a>(
    remembered: Option<&'a OnlineClient>,
    origin: Option<&str>,
    secret: &str,
) -> Option<&'a OnlineClient> {
    remembered.filter(|client| secret.is_empty() && origin == Some(client.origin()))
}

fn valid_publisher_token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn online_controls_blocked(busy: bool, online_permitted: bool) -> Option<&'static str> {
    if busy {
        Some("Wait for the current operation to finish.")
    } else if !online_permitted {
        Some("Turn off Work Offline in Settings to contact the host.")
    } else {
        None
    }
}

fn publisher_credentials(
    ui: &mut Ui,
    dialog: &mut Dialog,
    remembered: Option<&OnlineClient>,
) -> (Option<String>, bool) {
    if dialog.owner.is_none() {
        ui.label("Host address");
        ui.add(
            TextEdit::singleline(&mut dialog.host)
                .char_limit(512)
                .desired_width(ui.available_width())
                .hint_text("https://your-host.example.org"),
        )
        .on_hover_text("Enter the HTTPS address supplied by the host operator. RidgeCast sends your publisher token only to this host.")
        .on_disabled_hover_text("Wait for the current operation to finish.");
    }
    let origin = OnlineClient::publisher_origin(&dialog.host).ok();
    let connected = matching_publisher(remembered, origin.as_deref(), &dialog.secret).is_some();
    if let Some(host) = &origin {
        let host_label = if connected {
            format!("Connected as publisher on {host}")
        } else {
            format!("Host  {host}")
        };
        ui.label(host_label);
    }
    ui.label("Publisher token");
    secret_field(
        ui,
        &mut dialog.secret,
        "ridgecast_online_publisher_secret",
        if connected {
            "Different publisher token (optional)"
        } else {
            "Publisher token"
        },
        80,
        "Use the token created for this RidgeCast host. It grants management of every network on that host.",
    );
    let reuse = matching_publisher(remembered, origin.as_deref(), &dialog.secret).is_some();
    (origin, reuse)
}

fn owner_connect_form(ui: &mut Ui, file: &OwnerFile, busy: bool, online_permitted: bool) -> bool {
    ui.heading("Open Online Network");
    ui.label(format!("Network  {}", file.title()));
    ui.label(format!("Host  {}", file.origin()));
    ui.label(ADMIN_FILE_WARNING);
    let blocked = online_controls_blocked(busy, online_permitted);
    button_with_reason(
        ui,
        blocked.is_none(),
        "Connect",
        "Send this file's admin token to the HTTPS host shown above and open the network as its administrator.",
        blocked.unwrap_or_default(),
    )
}

fn create_owner_form(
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
    let (origin, reuse) = ui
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
    ui.label(ADMIN_FILE_WARNING);
    ui.label("The file stores the admin key in plain text. Every copy grants the same access.");
    if !retry {
        ui.label(
            "Choose where to save the admin file. RidgeCast creates the network after saving it.",
        );
    }
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        if origin.is_none() {
            Some("Enter a valid HTTPS host address.")
        } else if !reuse && !valid_publisher_token(&dialog.secret) {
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
    if button_with_reason(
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
            ui.label("The field review stopped. Reopen Publish Shared Copy to try again.");
            return;
        }
        _ => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reviewing custom node fields…");
            });
            return;
        }
    };
    if preview.too_many_nodes {
        ui.label(format!("Online networks support up to {MAX_NODES} nodes. Open a smaller local network to publish."));
        return;
    }
    if preview.unmaterialized_builtin {
        ui.label("The shared copy includes built-in radio systems assigned to legacy nodes. Calculated results for those nodes may change.");
    }
    if preview.missing_target {
        ui.label(
            "Antennas with missing aiming targets use their stored bearings in the shared copy.",
        );
    }
    if preview.fields.is_empty() {
        if !preview.fields_omitted {
            ui.label("No custom node fields to share.");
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

fn publisher_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    remembered: Option<&OnlineClient>,
    busy: bool,
    online_permitted: bool,
) -> Option<Action> {
    let publish = dialog.screen == Screen::Publish;
    ui.heading(if publish {
        "Publish Shared Copy"
    } else {
        "Manage Published Networks"
    });
    let (valid_host, reuse) = ui.add_enabled_ui(!busy, |ui| {
        let (origin, reuse) = publisher_credentials(ui, dialog, remembered);
        if publish {
            ui.label("Network name");
            ui.add(TextEdit::singleline(&mut dialog.title).char_limit(160)
                .desired_width(ui.available_width()).hint_text("Network name"))
                .on_hover_text("This name appears when a recipient opens the invitation.")
                .on_disabled_hover_text("Wait for the current operation to finish.");
            ui.label("Shares exact coordinates, inactive and hidden sites, radio systems, and node groups. The host operator and its provider can access this data. Coverage, terrain, and overlays stay local.");
            publish_fields(ui, dialog.preview.as_ref().map(|(_, state)| state), &mut dialog.included_fields);
        }
        (origin.is_some(), reuse)
    }).inner;
    let disabled = if busy {
        Some("Wait for the current online network operation to finish.")
    } else if !online_permitted {
        Some("Turn off Work Offline in Settings to contact the host.")
    } else if !valid_host {
        Some("Enter a valid HTTPS host address.")
    } else if !reuse && !valid_publisher_token(&dialog.secret) {
        Some("Enter the host's 64-character lowercase hexadecimal publisher token.")
    } else if publish && dialog.title.trim().is_empty() {
        Some("Enter a name for the shared network.")
    } else if publish && dialog.title.trim().encode_utf16().count() > MAX_ATTRIBUTE_NAME_UNITS {
        Some("Shorten the shared network name.")
    } else if publish {
        match dialog.preview.as_ref().map(|(_, state)| state) {
            Some(PreviewState::Ready(preview)) if !preview.too_many_nodes => None,
            Some(PreviewState::Ready(_)) => Some("This network exceeds the shared node limit."),
            Some(PreviewState::Failed) => {
                Some("Reopen Publish Shared Copy to prepare the field review.")
            }
            _ => Some("Wait for the custom field review to finish."),
        }
    } else {
        None
    };
    let help = if publish {
        "Upload the reviewed data to the host shown here. Your local network stays open."
    } else {
        "List the networks you can manage on this host."
    };
    button_with_reason(
        ui,
        disabled.is_none(),
        if publish { "Publish" } else { "Connect" },
        help,
        disabled.unwrap_or(help),
    )
    .then_some(if publish {
        Action::Publish
    } else {
        Action::Connect
    })
}

fn invitation_description(invite: &Invite) -> String {
    let role = match invite.access {
        Access::View => "View",
        Access::Edit => "Edit",
        access => role_label(access),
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

fn manage_invites_form(
    ui: &mut Ui,
    dialog: &mut Dialog,
    invites: Option<&[Invite]>,
    busy: bool,
    online_permitted: bool,
) -> Option<Action> {
    let mut action = None;
    let blocked = online_controls_blocked(busy, online_permitted);
    let enabled = blocked.is_none();
    let disabled = blocked.unwrap_or_default();
    ui.label("Anyone with an invitation can use or forward it. Viewers can save a local copy.");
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
            ui.add(egui::DragValue::new(&mut dialog.days).range(1..=365).suffix(" days"))
                .on_hover_text("Choose how long the invitation grants its selected access.")
                .on_disabled_hover_text(create_reason);
        });
    });
    if !awaiting_copy
        && button_with_reason(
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
        if button_with_reason(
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
            "Save Local Copy…",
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

struct DialogFooter<'a> {
    progress: Option<&'static str>,
    status: Option<&'a str>,
    close: Option<(&'static str, bool)>,
    confirm_close: bool,
}

impl DialogFooter<'_> {
    fn show(self, ui: &mut Ui) -> Option<Action> {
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

impl RidgeCastApp {
    pub(crate) fn show_online_file_menu(&mut self, ui: &mut Ui) {
        let available = self.online_permitted() && self.online_networks.pending.is_none();
        let unavailable = if !self.online_permitted() {
            "Turn off Work Offline in Settings to connect to a shared network."
        } else {
            "Wait for the current online network operation to finish."
        };
        let online = self.online_networks.active.is_some();
        let refresh = available
            && self
                .online_networks
                .active
                .as_ref()
                .is_some_and(|active| !active.revoked);
        let access = self
            .online_networks
            .active
            .as_ref()
            .map(|active| active.baseline.access);
        let share = refresh && access.is_some_and(Access::can_manage);
        if button_with_reason(
            ui,
            available,
            "New Online Network…",
            "Create an empty network on your HTTPS host. Use File → Open Network… to reopen its private admin file.",
            unavailable,
        ) {
            let mut dialog = Dialog::create_owner();
            if let Some(client) = &self.online_networks.publisher {
                dialog.host = client.origin().to_owned();
            }
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if button_with_reason(
            ui,
            available,
            "Open Shared Network…",
            "Paste a RidgeCast invitation and see its host before connecting. Turn off Work Offline to open it.",
            unavailable,
        ) {
            self.online_networks.status = None;
            self.online_networks.dialog = Some(Dialog::new(Screen::Paste));
            ui.close();
        }
        if button_with_reason(
            ui,
            available && !online,
            "Publish Shared Copy…",
            "Upload a copy of the current nodes and radio settings using a publisher token. Your local file stays open.",
            if available {
                "Open a local network before publishing it as a shared copy."
            } else {
                unavailable
            },
        ) {
            let mut dialog = Dialog::new(Screen::Publish);
            if let Some(client) = &self.online_networks.publisher {
                dialog.host = client.origin().to_owned();
            }
            dialog.title = self
                .current_network_path
                .as_deref()
                .and_then(std::path::Path::file_stem)
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if button_with_reason(
            ui,
            available,
            "Manage Published Networks…",
            "Connect to your host with its publisher token to open and manage previously published networks.",
            unavailable,
        ) {
            self.online_networks.status = None;
            self.online_networks.dialog = Some(if self.online_networks.publisher.is_some() {
                Dialog::published()
            } else {
                Dialog::new(Screen::Connect)
            });
            ui.close();
        }
        if online {
            if button_with_reason(
                ui,
                refresh,
                "Refresh Shared Network",
                "Fetch the current shared nodes. RidgeCast asks what to do with any unsaved changes first.",
                if available {
                    "Get a new invitation to open this network again."
                } else {
                    unavailable
                },
            ) {
                self.request_online_refresh(ui.ctx());
                ui.close();
            }
            if button_with_reason(
                ui,
                share,
                "Manage Invitations…",
                "List, create, or revoke view and edit invitations for this network.",
                if available {
                    "Open this network as its administrator or publisher to manage invitations."
                } else {
                    unavailable
                },
            ) {
                self.online_networks.invites.clear();
                self.online_networks.invite_list_loaded = false;
                self.online_networks.dialog = Some(Dialog::new(Screen::Share));
                self.request_invites(ui.ctx(), None);
                ui.close();
            }
        }
    }

    pub(crate) fn show_online_status(&mut self, ui: &mut Ui) {
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let role = if self
            .online_networks
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.screen == Screen::Unpublished)
        {
            "Unpublished"
        } else if active.revoked {
            "Access ended"
        } else {
            role_label(active.baseline.access)
        };
        let recent = active.last_read.elapsed().as_secs();
        let state = if self.online_networks.is_saving() {
            "Saving…"
        } else if !self.online_permitted() {
            "Work Offline"
        } else if self.document_save.dirty {
            "Unsaved changes"
        } else {
            "Online"
        };
        let badge = if active.revoked {
            role.to_owned()
        } else {
            format!("{state} · {role}")
        };
        ui.label(badge).on_hover_text(format!(
            "{} on {}. Last opened or refreshed {recent} seconds ago. Coverage runs on this computer.",
            active.baseline.title, active.client.origin(),
        ));
        if let Some(status) = &self.online_networks.status {
            ui.small(status)
                .on_hover_text("Most recent online network operation.");
        }
    }

    pub(crate) fn show_online_dialog(&mut self, ctx: &Context) {
        let Some(mut dialog) = self
            .online_networks
            .dialog
            .take()
            .or_else(|| self.online_networks.access_ended().then(Dialog::revoked))
        else {
            return;
        };
        if (dialog.screen.access_ended() && !self.online_networks.access_ended())
            || dialog
                .preview
                .as_ref()
                .is_some_and(|((epoch, _), _)| *epoch != self.network_document.epoch)
        {
            return;
        }
        let pending = self
            .online_networks
            .pending
            .as_ref()
            .map(|pending| pending.kind);
        let busy = pending.is_some();
        let checking_transition =
            self.network_document.transition.is_some() || self.network_close_rx.is_some();
        let local_action_blocked = busy || checking_transition;
        let network_action_reason =
            online_controls_blocked(local_action_blocked, self.online_permitted());
        dialog.discard_sent_secret(busy);
        if dialog.screen == Screen::Publish && !busy {
            self.update_publish_preview(ctx, &mut dialog);
        }
        let mut action = None;
        let mut footer_action = None;
        let open_in_flight = matches!(pending, Some(Job::Open { .. }));
        let can_dismiss =
            !checking_transition && !self.show_new_network_confirm && !dialog.screen.access_ended();
        let footer = DialogFooter {
            progress: pending.map(|job| match job {
                Job::Copy => "Saving local copy…",
                Job::OwnerPath => "Choose where to save the private admin file…",
                Job::ReadOwner => "Reading the selected admin file…",
                Job::Create { .. } => "Creating the online network…",
                _ => "Contacting the host…",
            }),
            status: self.online_networks.status.as_deref(),
            close: can_dismiss.then_some((
                if open_in_flight {
                    "Cancel Open"
                } else {
                    "Close"
                },
                !busy || open_in_flight,
            )),
            confirm_close: dialog.confirm_close,
        };
        let modal = egui::Modal::new(egui::Id::new("online_network_dialog")).show(ctx, |ui| {
            ui.set_width(465.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
            crate::app::ui::window_layout::scrolling_body_with_footer(ui, |ui| {
                match dialog.screen {
                    Screen::Paste => {
                        ui.heading("Open Shared Network");
                        action = invitation_form(ui, &mut dialog.secret, busy || checking_transition, self.online_permitted()).map(Action::Open);
                    }
                    Screen::Opening => {
                        ui.heading("Open Shared Network");
                        if !busy {
                            ui.label("Your current network is still open.");
                            if button(ui, true, "Paste Another Link", "Enter a new invitation or retry with the original one.") {
                                dialog = Dialog::new(Screen::Paste);
                            }
                        }
                    }
                    Screen::OpeningOwner => {
                        ui.heading(if matches!(pending, Some(Job::Create { .. })) {
                            "New Online Network"
                        } else {
                            "Open Online Network"
                        });
                        if !busy {
                            ui.label("Your current network is still open.");
                        }
                    }
                    Screen::CreateOwner => action = create_owner_form(
                        ui, &mut dialog, self.online_networks.publisher.as_ref(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::ConnectOwner => {
                        if let Some((file, _)) = &dialog.owner
                            && owner_connect_form(ui, file, busy || checking_transition, self.online_permitted())
                        {
                            action = Some(Action::ConnectOwner);
                        }
                    }
                    Screen::Publish | Screen::Connect => action = publisher_form(
                        ui, &mut dialog, self.online_networks.publisher.as_ref(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::Published => {
                        ui.heading("Published Networks");
                        if let Some(client) = &self.online_networks.publisher {
                            ui.label(format!("Connected as publisher on {}", client.origin()));
                        }
                        if self.online_networks.published.is_empty() {
                            ui.label("This host has no published networks.");
                        }
                        for network in &self.online_networks.published {
                            ui.push_id(network.id.as_str(), |ui| {
                                if button_with_reason(ui, network_action_reason.is_none(), &network.title, "Open this network as publisher so you can edit it and manage invitations.", network_action_reason.unwrap_or_default()) {
                                    action = Some(Action::OpenPublished(network.id.clone()));
                                }
                            });
                        }
                        if button_with_reason(ui, network_action_reason.is_none(), "Change or Refresh Host…", "Refresh this host's list or connect to another host with its publisher token.", network_action_reason.unwrap_or_default()) {
                            dialog = Dialog::new(Screen::Connect);
                            if let Some(client) = &self.online_networks.publisher {
                                dialog.host = client.origin().to_owned();
                            }
                        }
                    }
                    Screen::Share => {
                        ui.heading("Manage Invitations");
                        if let Some(active) = &self.online_networks.active {
                            ui.label(&active.baseline.title);
                            ui.weak(active.client.origin());
                        }
                        action = manage_invites_form(
                            ui, &mut dialog, self.online_networks.invite_list_loaded
                                .then_some(self.online_networks.invites.as_slice()),
                            busy || checking_transition, self.online_permitted(),
                        );
                    }
                    Screen::Revoked | Screen::Unpublished => {
                        let unpublished = dialog.screen == Screen::Unpublished;
                        if unpublished {
                            ui.heading("Network Unpublished");
                            ui.label("The host removed this network and ended every invitation. Save a local copy if you want to keep the open network.");
                        } else {
                            ui.heading("Shared Access Ended");
                            let access = self.online_networks.active.as_ref().map(|active| active.baseline.access);
                            ui.label(match access {
                                Some(Access::Admin) => "This admin file can no longer access the network. Ask the host operator to check the network and its credentials.",
                                Some(Access::Publisher) => "Ask the host operator to check that the network is still published and the publisher token is current.",
                                _ => "Ask the person who sent you the link for a new invitation if the network is still shared.",
                            });
                        }
                        if (unpublished || self.document_save.dirty) && button_with_reason(ui, !local_action_blocked, "Save Local Copy…",
                            "Save the open network in a separate file that you can open offline.", "Wait for the current operation to finish.") {
                            action = Some(Action::CopyLocal);
                        }
                        if !unpublished && button_with_reason(ui, network_action_reason.is_none(), "Paste New Link…", "Open a replacement invitation. RidgeCast asks what to do with pending changes before switching.", network_action_reason.unwrap_or_default()) {
                            dialog = Dialog::new(Screen::Paste);
                        }
                        if button_with_reason(ui, !local_action_blocked, "Close Shared Network", "Close this shared view after handling any unsaved work.", "Wait for the current operation to finish.") {
                            action = Some(Action::CloseRevoked);
                        }
                    }
                }
            }, |ui| footer_action = footer.show(ui));
        });
        let dismiss = can_dismiss && (!busy || open_in_flight) && modal.should_close();
        let action = footer_action
            .or(action)
            .or(dismiss.then_some(Action::Close));
        match action {
            Some(Action::KeepDialogOpen) => {
                dialog.confirm_close = false;
                self.online_networks.dialog = Some(dialog);
            }
            Some(Action::Close) if dialog.has_uncopied_link() => {
                dialog.confirm_close = true;
                self.online_networks.dialog = Some(dialog);
            }
            Some(Action::Close | Action::CloseWithoutCopying) => {
                if open_in_flight {
                    self.network_document.cancel_load();
                }
                if matches!(
                    self.network_document.transition,
                    Some(DocumentTransition::Online(_))
                ) {
                    self.network_close_rx = None;
                    self.cancel_document_transition();
                }
            }
            Some(Action::CloseRevoked) => {
                self.online_networks.dialog = Some(dialog);
                self.request_new_network(ctx);
            }
            action => {
                self.handle_online_action(ctx, &mut dialog, action);
                if self.online_networks.dialog.is_none() {
                    self.online_networks.dialog = Some(dialog);
                }
            }
        }
    }

    fn update_publish_preview(&self, ctx: &Context, dialog: &mut Dialog) {
        let revision = (
            self.network_document.epoch,
            self.network_document.authored_revision(),
        );
        if dialog
            .preview
            .as_ref()
            .is_none_or(|(started, _)| *started != revision)
        {
            let mesh = self.mesh.analysis_source_snapshot();
            let (sender, receiver) = mpsc::channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = sender.send(PublishPreview::collect(&mesh));
                ctx.request_repaint();
            });
            dialog.preview = Some((revision, PreviewState::Pending(receiver)));
            return;
        }
        let Some((_, state)) = &mut dialog.preview else {
            return;
        };
        let PreviewState::Pending(receiver) = state else {
            return;
        };
        match receiver.try_recv() {
            Ok(preview) => {
                dialog.included_fields.retain(|key| {
                    preview
                        .fields
                        .binary_search_by(|(field, _)| field.cmp(key))
                        .is_ok()
                });
                *state = PreviewState::Ready(preview);
            }
            Err(mpsc::TryRecvError::Disconnected) => *state = PreviewState::Failed,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120))
            }
        }
    }

    fn handle_online_action(&mut self, ctx: &Context, dialog: &mut Dialog, action: Option<Action>) {
        match action {
            Some(Action::Open(link)) => {
                // Keep the paste form intact until the user resolves the current document.
                // Starting the actual open replaces this dialog and drops the pasted text.
                self.request_document_transition(
                    ctx,
                    DocumentTransition::Online(OnlineTarget::Invitation(link)),
                );
            }
            Some(Action::OpenPublished(id)) => {
                if let Some(client) = self.online_networks.publisher.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Publisher(client, id)),
                    );
                }
            }
            Some(Action::ConnectOwner) => {
                if let Some((file, path)) = dialog.owner.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Admin { file, path }),
                    );
                }
            }
            Some(Action::CreateOwner(origin)) => self.request_create_online_network(
                ctx,
                origin,
                dialog.title.trim().to_owned(),
                dialog.secret.clone(),
                dialog.owner.clone(),
            ),
            Some(Action::Publish | Action::Connect) if self.start_online_action() => {
                let host = dialog.host.trim().to_owned();
                let origin = OnlineClient::publisher_origin(&host).ok();
                let reused = matching_publisher(
                    self.online_networks.publisher.as_ref(),
                    origin.as_deref(),
                    &dialog.secret,
                )
                .cloned();
                let token = dialog.secret.clone();
                let submitting_secret =
                    (!token.is_empty()).then(|| Arc::new(AtomicBool::new(false)));
                dialog.submitting_secret = submitting_secret.clone();
                let title = dialog.title.trim().to_owned();
                let included = dialog.included_fields.clone();
                let publish = matches!(action, Some(Action::Publish));
                if publish {
                    self.flush_open_node_edit();
                    self.commit_systems_edit();
                    self.commit_groups_edit();
                }
                let capture = publish.then(|| self.capture_document());
                let job = if publish {
                    Job::Publish
                } else {
                    Job::Publisher
                };
                self.online_networks
                    .spawn(ctx, self.network_document.epoch, job, move || {
                        let result = (|| {
                            let client = match reused {
                                Some(client) => client,
                                None => OnlineClient::for_publisher(&host, &token)?,
                            };
                            drop(token);
                            let mark_sent = || {
                                if let Some(sent) = &submitting_secret {
                                    sent.store(true, Ordering::Release);
                                }
                            };
                            if let Some(capture) = capture {
                                let mut data =
                                    SharedData::capture_for_publication(&capture.authored_state())?;
                                filter_publish_attributes(&mut data, &included);
                                let body = OnlineClient::prepare_publication(&title, &data)?;
                                let publication = client.publish_prepared(body);
                                if !matches!(publication, Err(OnlineError::Offline)) {
                                    mark_sent();
                                }
                                let snapshot = publication?;
                                let networks = client.list_networks().ok();
                                Ok(Reply::Published(
                                    client,
                                    NetworkSummary {
                                        id: snapshot.id,
                                        title: snapshot.title,
                                    },
                                    networks,
                                ))
                            } else {
                                let networks = client.list_networks();
                                if !matches!(networks, Err(OnlineError::Offline)) {
                                    mark_sent();
                                }
                                let networks = networks?;
                                Ok(Reply::Publisher(client, networks))
                            }
                        })();
                        result.unwrap_or_else(Reply::Failed)
                    });
            }
            Some(Action::CreateInvite) => {
                self.request_invites(
                    ctx,
                    Some(InviteAction::Create {
                        label: dialog.label.trim().to_owned(),
                        access: dialog.access,
                        days: dialog.days,
                    }),
                );
            }
            Some(Action::RefreshInvites) => self.request_invites(ctx, None),
            Some(Action::Revoke(id)) => {
                self.request_invites(ctx, Some(InviteAction::Revoke(id)));
            }
            Some(Action::Unpublish) => self.request_invites(ctx, Some(InviteAction::Unpublish)),
            Some(Action::CopyLocal) => self.request_online_copy(ctx),
            _ => {}
        }
    }

    fn request_invites(&mut self, ctx: &Context, action: Option<InviteAction>) {
        if !self.start_online_action() {
            return;
        }
        let Some(active) = self
            .online_networks
            .active
            .as_ref()
            .filter(|active| !active.revoked && active.baseline.access.can_manage())
        else {
            return;
        };
        let id = active.baseline.id.clone();
        let client = active.client.clone();
        let outcome_help = match &action {
            Some(InviteAction::Create { .. }) => Some(
                "An invitation may have been created. Refresh the list before trying again. Revoke any new invitation whose link you could not copy.",
            ),
            Some(InviteAction::Revoke(_)) => {
                Some("The invitation may have been revoked. Refresh the list to check.")
            }
            Some(InviteAction::Unpublish) => Some(
                "The network may have been unpublished. Check Manage Published Networks or ask the host operator to verify.",
            ),
            None => None,
        };
        self.online_networks
            .spawn(ctx, self.network_document.epoch, Job::Invite, move || {
                let result = (|| {
                    match action {
                        Some(InviteAction::Create {
                            label,
                            access,
                            days,
                        }) => {
                            let invite = client.create_invite(&id, &label, access, days)?;
                            let link = client.invite_link(&id, &invite.token)?;
                            // Keep the one-time link even when the list refresh fails.
                            Ok(Reply::InviteCreated(
                                invite.id,
                                link,
                                client.list_invites(&id).ok(),
                            ))
                        }
                        Some(InviteAction::Revoke(invite)) => {
                            client.revoke_invite(&id, &invite)?;
                            Ok(Reply::InviteRevoked(invite, client.list_invites(&id).ok()))
                        }
                        Some(InviteAction::Unpublish) => {
                            client.delete_network(&id)?;
                            Ok(Reply::Unpublished(id))
                        }
                        None => Ok(Reply::Invites(client.list_invites(&id)?)),
                    }
                })();
                result.unwrap_or_else(|error: OnlineError| {
                    if error.is_ambiguous()
                        && let Some(help) = outcome_help
                    {
                        Reply::InviteOutcomeUnknown(error, help)
                    } else {
                        Reply::Failed(error)
                    }
                })
            });
    }
}

enum InviteAction {
    Create {
        label: String,
        access: Access,
        days: u16,
    },
    Revoke(String),
    Unpublish,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn painted_text_position(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    let position = text.pos + egui::vec2(4.0, 4.0);
                    shape.clip_rect.contains(position).then_some(position)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("Could not find {label}"))
    }

    fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    #[test]
    fn owner_file_connects_only_after_clicking_connect_at_the_shown_origin() {
        let ctx = Context::default();
        let file = OwnerFile::new("https://mesh.example.org:8443", "Hilltop").unwrap();
        let render = |events| {
            let mut connect = false;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    connect = owner_connect_form(ui, &file, false, true);
                },
            );
            (output, connect)
        };
        let (initial, connect) = render(Vec::new());
        assert!(!connect);
        painted_text_position(&initial, "Host  https://mesh.example.org:8443");
        let (_, connect) = render(click_at(painted_text_position(&initial, "Connect")));
        assert!(connect);
    }

    #[test]
    fn unnamed_invitation_can_be_created() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Share);
        dialog.label = "   ".into();
        let mut render = |events| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true);
                },
            );
            (output, action)
        };
        let (initial, action) = render(Vec::new());
        assert!(action.is_none());
        let (_, action) = render(click_at(painted_text_position(
            &initial,
            "Create Invitation",
        )));
        assert!(matches!(action, Some(Action::CreateInvite)));
    }

    #[test]
    fn an_unavailable_invitation_list_can_be_retried() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Share);
        let mut render = |events, invites: Option<&[Invite]>| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = manage_invites_form(ui, &mut dialog, invites, false, true);
                },
            );
            (output, action)
        };
        let (unavailable, _) = render(Vec::new(), None);
        painted_text_position(&unavailable, "The invitation list is unavailable.");
        let (_, action) = render(
            click_at(painted_text_position(&unavailable, "Refresh Invitations")),
            None,
        );
        assert!(matches!(action, Some(Action::RefreshInvites)));
        let (empty, _) = render(Vec::new(), Some(&[]));
        painted_text_position(&empty, "No active invitations.");
    }

    #[test]
    fn revoking_an_invitation_requires_confirming_the_selected_row() {
        let ctx = Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(510.0, 640.0));
        let mut dialog = Dialog::new(Screen::Share);
        let invite = crate::app::online_api::Invite {
            id: "10000000-0000-4000-8000-000000000001".into(),
            label: "Survey crew".into(),
            access: Access::Edit,
            expires_at: u64::MAX,
        };
        let mut render = |events| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = manage_invites_form(
                        ui,
                        &mut dialog,
                        Some(std::slice::from_ref(&invite)),
                        false,
                        true,
                    );
                },
            );
            (output, action)
        };
        let (initial, _) = render(Vec::new());
        let revoke = painted_text_position(&initial, "Revoke");
        render(vec![egui::Event::PointerMoved(revoke)]);
        let (_, action) = render(click_at(revoke));
        assert!(action.is_none());
        let (confirm, action) = render(Vec::new());
        assert!(action.is_none());
        let confirm = painted_text_position(&confirm, "Confirm Revoke");
        render(vec![egui::Event::PointerMoved(confirm)]);
        let (_, action) = render(click_at(confirm));
        assert!(matches!(action, Some(Action::Revoke(id)) if id == invite.id));
    }

    #[test]
    fn only_revoking_the_latest_invitation_clears_its_copy_button() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Share);
        let link = ShareLink::parse(&format!(
            "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
            "ab".repeat(32)
        ))
        .unwrap();
        dialog.set_invitation("latest".into(), link);
        let has_copy_button = |dialog: &mut Dialog| {
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                manage_invites_form(ui, dialog, Some(&[]), false, true);
            });
            output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Copy New Link")
            })
        };
        dialog.clear_invitation("previous");
        assert!(has_copy_button(&mut dialog));
        dialog.clear_invitation("latest");
        assert!(!has_copy_button(&mut dialog));
    }

    #[test]
    fn an_uncopied_link_leaves_copy_as_the_primary_invitation_action() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Share);
        let link = ShareLink::parse(&format!(
            "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
            "ab".repeat(32)
        ))
        .unwrap();
        dialog.set_invitation("latest".into(), link);
        assert!(dialog.has_uncopied_link());
        let mut render = |events| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true),
            );
            (output, action)
        };
        let (output, _) = render(Vec::new());
        assert!(!output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Create Invitation")
        }));
        let (output, _) = render(click_at(painted_text_position(&output, "Copy New Link")));
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text.ends_with(&"ab".repeat(32)))
        }));
        assert!(!dialog.has_uncopied_link());
    }

    #[test]
    fn narrow_invitation_modal_keeps_status_and_safe_close_actions_visible() {
        let ctx = Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(310.0, 260.0));
        let render = |events| {
            let mut action = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |root| {
                    egui::Modal::new(egui::Id::new("invitation_footer_test")).show(
                        root.ctx(),
                        |ui| {
                            ui.set_width(278.0);
                            crate::app::ui::window_layout::scrolling_body_with_footer(
                                ui,
                                |ui| {
                                    for index in 0..50 {
                                        ui.label(format!("Field team {index}"));
                                    }
                                },
                                |ui| {
                                    action = DialogFooter {
                                        progress: None,
                                        status: Some("Invitation created."),
                                        close: Some(("Close", true)),
                                        confirm_close: true,
                                    }
                                    .show(ui);
                                },
                            );
                        },
                    );
                },
            );
            (output, action)
        };
        for _ in 0..7 {
            render(Vec::new());
        }
        let (output, _) = render(Vec::new());
        let status = painted_text_position(&output, "Invitation created.");
        let help = painted_text_position(&output, "Online Network Help");
        let keep = painted_text_position(&output, "Keep Dialog Open");
        let close = painted_text_position(&output, "Close Without Copying");
        assert!(
            [status, help, keep, close]
                .into_iter()
                .all(|pos| screen.contains(pos))
        );
        assert!(status.y < keep.y);
        assert!(keep.y < close.y || (keep.y == close.y && keep.x < close.x));
        let (_, action) = render(click_at(keep));
        assert!(matches!(action, Some(Action::KeepDialogOpen)));
        let (output, _) = render(Vec::new());
        let close = painted_text_position(&output, "Close Without Copying");
        render(vec![egui::Event::PointerMoved(close)]);
        let (_, action) = render(click_at(close));
        assert!(matches!(action, Some(Action::CloseWithoutCopying)));
    }

    #[test]
    fn preview_counts_existing_fields_and_only_selected_fields_are_shared() {
        use crate::graph::models::NodeProfile;

        let mut mesh = MeshNetwork::new();
        for (id, fields) in [
            (1, [("Site code", "0012"), ("Contact", "A")]),
            (2, [("Site code", "0049"), ("contact", "B")]),
        ] {
            mesh.add_node(NodeProfile {
                id,
                attributes: fields
                    .into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect(),
                ..Default::default()
            });
        }
        let preview = PublishPreview::collect(&mesh);
        assert_eq!(
            preview.fields,
            vec![
                ("Contact".into(), 1),
                ("Site code".into(), 2),
                ("contact".into(), 1)
            ]
        );
        let mut data = SharedData::capture(&mesh.to_state()).unwrap();
        filter_publish_attributes(&mut data, &BTreeSet::from(["Site code".to_owned()]));
        assert_eq!(
            data.nodes[0].attributes,
            BTreeMap::from([("Site code".to_owned(), "0012".to_owned())])
        );
        assert_eq!(mesh.get_node(1).unwrap().attributes.len(), 2);
    }

    #[test]
    fn preview_caps_field_names_but_keeps_the_full_count_of_listed_fields() {
        use crate::graph::models::NodeProfile;

        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            attributes: (0..=MAX_ATTRIBUTE_FIELDS)
                .map(|index| (format!("field {index:03}"), String::new()))
                .collect(),
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            attributes: BTreeMap::from([("field 000".into(), "other".into())]),
            ..Default::default()
        });
        let preview = PublishPreview::collect(&mesh);
        assert_eq!(preview.fields.len(), MAX_ATTRIBUTE_FIELDS);
        assert_eq!(preview.fields[0], ("field 000".into(), 2));
        assert!(preview.fields_omitted);
    }

    #[test]
    fn publish_form_shows_remembered_publisher_and_field_counts() {
        let ctx = Context::default();
        let secret = "ab".repeat(32);
        let publisher = OnlineClient::for_publisher("https://mesh.example.org", &secret).unwrap();
        let mut dialog = Dialog::new(Screen::Publish);
        dialog.host = "https://mesh.example.org/".into();
        dialog.title = "Mesh sites".into();
        dialog.preview = Some((
            (0, 0),
            PreviewState::Ready(PublishPreview {
                fields: vec![("Site code".into(), 2)],
                ..Default::default()
            }),
        ));
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            assert!(publisher_form(ui, &mut dialog, Some(&publisher), false, true).is_none());
        });
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(
            text.iter()
                .any(|text| text.contains("Connected as publisher on https://mesh.example.org"))
        );
        assert!(text.iter().any(|text| text.contains("Site code · 2 sites")));
        assert!(!text.iter().any(|text| text.contains(&secret)));
    }

    #[test]
    fn credential_draft_survives_validation_until_network_submission() {
        let mut dialog = Dialog::new(Screen::Publish);
        dialog.secret = Zeroizing::new("a".repeat(64));
        let sent = Arc::new(AtomicBool::new(false));
        dialog.submitting_secret = Some(sent.clone());
        dialog.discard_sent_secret(false);
        assert_eq!(dialog.secret.len(), 64);
        dialog.submitting_secret = Some(sent.clone());
        sent.store(true, Ordering::Release);
        dialog.discard_sent_secret(true);
        assert!(dialog.secret.is_empty());
    }

    #[test]
    fn invitation_form_exposes_host_and_discards_plaintext_undo_history() {
        let ctx = Context::default();
        let token = "a1".repeat(32);
        let mut value = format!(
            "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{token}"
        );
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            assert!(invitation_form(ui, &mut value, false, true).is_none());
        });
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(text.iter().any(|text| text.contains("mesh.example.org")));
        assert!(text.iter().any(|text| text.contains("Open Network")));
        assert!(!text.iter().any(|text| text.contains(&token)));
        let state =
            egui::TextEdit::load_state(&ctx, egui::Id::new("ridgecast_online_guest_invitation"))
                .expect("invitation widget state");
        let empty = egui::text::CCursorRange::one(egui::text::CCursor::new(0));
        assert!(!state.undoer().has_undo(&(empty, String::new())));
    }
}
