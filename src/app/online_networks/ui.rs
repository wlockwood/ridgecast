use super::{
    Access, Invite, Job, NetworkSummary, OnlineClient, OnlineError, OnlineTarget, OwnerFile, Reply,
    RidgeCastApp, ShareLink, SharedData, WorkingFile,
    conflict_ui::ConflictReview,
    publisher::PublisherCredential,
    working_session::{SyncState, is_managed_publisher_file},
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
const TURN_OFF_OFFLINE: &str = "Turn off Work Offline to let RidgeCast contact the host. Other RidgeCast downloads and pending uploads can also resume.";
const CLIPBOARD_UNAVAILABLE: &str =
    "No text could be read from the clipboard. Paste the invitation into the field directly.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Guide,
    Paste,
    Opening,
    OpeningManaged,
    OpeningOwner,
    CreateOwner,
    ConnectOwner,
    OpenWorking,
    Publish,
    Connect,
    ReconnectPublisher,
    Published,
    Share,
    SyncConflict,
    Unpublished,
}

impl Screen {
    fn access_ended(self) -> bool {
        self == Self::Unpublished
    }

    fn uses_host(self) -> bool {
        matches!(
            self,
            Self::Guide
                | Self::Paste
                | Self::CreateOwner
                | Self::ConnectOwner
                | Self::Publish
                | Self::Connect
                | Self::ReconnectPublisher
                | Self::Published
                | Self::Share
                | Self::SyncConflict
        )
    }
}

#[derive(Default)]
struct InvitationClipboard {
    revision: u64,
    pending: Option<ClipboardRead>,
    message: Option<&'static str>,
}

struct ClipboardRead {
    revision: u64,
    receiver: mpsc::Receiver<Result<Zeroizing<String>, String>>,
}

impl InvitationClipboard {
    fn request(&mut self, ctx: &Context) {
        let receiver = crate::app::ui::windows::clipboard_worker(ctx, || {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.get_text())
                .map(Zeroizing::new)
                .map_err(|_| CLIPBOARD_UNAVAILABLE.to_owned())
        });
        self.pending = Some(ClipboardRead {
            revision: self.revision,
            receiver,
        });
        self.message = None;
    }

    fn poll(&mut self, secret: &mut Zeroizing<String>) {
        let Some(pending) = &self.pending else {
            return;
        };
        let value = match pending.receiver.try_recv() {
            Ok(value) => value.ok(),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let current = pending.revision == self.revision;
        self.pending = None;
        if !current {
            return;
        }
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            if value.len() <= 2048 {
                *secret = value;
            } else {
                self.message = Some("The clipboard text is too long for a RidgeCast invitation.");
            }
        } else {
            self.message = Some(CLIPBOARD_UNAVAILABLE);
        }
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
    from_guide: bool,
    reconnect_epoch: Option<u64>,
    host: String,
    secret: Zeroizing<String>,
    title: String,
    just_published: Option<String>,
    owner: Option<(OwnerFile, PathBuf)>,
    publish_admin: bool,
    working: Option<(Box<WorkingFile>, PathBuf)>,
    included_fields: BTreeSet<String>,
    preview: Option<((u64, u64), PreviewState)>,
    clipboard: InvitationClipboard,
    submitting_secret: Option<Arc<AtomicBool>>,
    label: String,
    access: Access,
    days: u16,
    invitation: Option<(String, ShareLink)>,
    link_copied: bool,
    confirm_close: bool,
    confirm_unpublish: bool,
    confirm_revoke: Option<String>,
    conflict_review: ConflictReview,
}

impl Dialog {
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            from_guide: false,
            reconnect_epoch: None,
            host: String::new(),
            secret: Zeroizing::default(),
            title: String::new(),
            just_published: None,
            owner: None,
            publish_admin: false,
            working: None,
            included_fields: BTreeSet::new(),
            preview: None,
            clipboard: InvitationClipboard::default(),
            submitting_secret: None,
            label: String::new(),
            access: Access::View,
            days: 7,
            invitation: None,
            link_copied: false,
            confirm_close: false,
            confirm_unpublish: false,
            confirm_revoke: None,
            conflict_review: ConflictReview::default(),
        }
    }

    pub(super) fn opening() -> Self {
        Self::new(Screen::Opening)
    }

    pub(super) fn opening_managed() -> Self {
        Self::new(Screen::OpeningManaged)
    }

    pub(super) fn wants_manage(&self) -> bool {
        self.screen == Screen::OpeningManaged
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

    pub(super) fn working_file(file: Box<WorkingFile>, path: PathBuf) -> Self {
        let mut dialog = Self::new(Screen::OpenWorking);
        dialog.working = Some((file, path));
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

    pub(super) fn published_copy(id: String) -> Self {
        let mut dialog = Self::published();
        dialog.just_published = Some(id);
        dialog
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

pub(super) fn filter_publish_attributes(data: &mut SharedData, included: &BTreeSet<String>) {
    for node in &mut data.nodes {
        node.attributes.retain(|key, _| included.contains(key));
    }
}

enum Action {
    Open(ShareLink),
    OpenPublished(String, bool),
    OpenFile,
    TurnOffOffline,
    ConnectOwner,
    OpenWorking,
    CreateOwner(String),
    Publish,
    PublishWithAdmin(String),
    Connect,
    ReconnectPublisher,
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
    action_button(ui, enabled, egui::Button::new(label), help, disabled)
}

pub(super) fn primary_button(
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

fn work_online_button(ui: &mut Ui) -> bool {
    button(ui, true, "Turn Off Work Offline", TURN_OFF_OFFLINE)
}

fn labeled_value(ui: &mut Ui, name: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.weak(name);
        ui.label(value);
    });
}

fn network_identity(ui: &mut Ui, title: &str, host: &str, role: Access) {
    labeled_value(ui, "Network", title);
    labeled_value(ui, "Host", host);
    labeled_value(ui, "Access", role.label());
}

fn secret_field(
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

fn invitation_form(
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
    let changed = ui.add_enabled_ui(!busy, |ui| {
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
        Some("Choose Turn Off Work Offline to contact the host.")
    } else {
        None
    }
}

fn recover_access(access: Access) -> &'static str {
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

fn owner_connect_form(ui: &mut Ui, file: &OwnerFile, busy: bool, online_permitted: bool) -> bool {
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

fn publisher_form(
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
    let valid_host = ui.add_enabled_ui(!busy, |ui| {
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

fn reconnect_form(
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
    ui.add_enabled_ui(!busy, |ui| {
        secret_field(ui, &mut dialog.secret, "ridgecast_online_reconnect_secret", "Leave blank to use the saved token", 80,
            "Use the token RidgeCast saved for this exact host. Paste the current token if the host operator replaced it.");
    });
    let blocked = online_controls_blocked(busy, online_permitted).or_else(|| {
        (!dialog.secret.is_empty() && !valid_publisher_token(&dialog.secret))
            .then_some("Enter the host's 64-character lowercase hexadecimal publisher token.")
    });
    primary_button(ui, blocked.is_none(), "Reconnect", "Verify publisher access to the network shown here and return to your current working file.", blocked.unwrap_or_default())
        .then_some(Action::ReconnectPublisher)
}

fn guide_form(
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

fn manage_invites_form(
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
    fn publisher_form_host(&self) -> &str {
        self.online_networks
            .active
            .as_ref()
            .filter(|active| {
                active.managed_publisher && (active.client.is_none() || active.revoked)
            })
            .map(|active| active.file.connection.origin())
            .or_else(|| {
                self.online_networks
                    .publisher_client()
                    .map(OnlineClient::origin)
            })
            .or(self
                .interface_preferences
                .online_publisher_origin
                .as_deref())
            .unwrap_or_default()
    }

    fn populate_publisher_form(&self, dialog: &mut Dialog) {
        dialog.host = self.publisher_form_host().to_owned();
        if dialog.screen == Screen::Publish {
            dialog.title = self
                .current_network_path
                .as_deref()
                .and_then(std::path::Path::file_stem)
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
        }
    }

    pub(crate) fn open_shared_network_form(&mut self) -> bool {
        if let Some(dialog) = &self.online_networks.dialog {
            return dialog.screen == Screen::Paste;
        }
        if self.online_networks.is_busy()
            || self.online_networks.local_update.is_open()
            || self.network_document.loading
            || self.network_document.transition.is_some()
        {
            return false;
        }
        self.online_networks.status = None;
        self.online_networks.dialog = Some(Dialog::new(Screen::Paste));
        true
    }

    pub(super) fn open_online_management(&mut self, ctx: &Context) {
        self.online_networks.invites.clear();
        self.online_networks.invite_list_loaded = false;
        self.online_networks.dialog = Some(Dialog::new(Screen::Share));
        if self.online_permitted() {
            self.request_invites(ctx, None);
        }
    }

    pub(crate) fn show_online_file_menu(
        &mut self,
        ui: &mut Ui,
        help: &mut crate::app::ui::menu_tooltip::FileMenuHelp,
    ) {
        let busy = self.online_networks.is_busy()
            || self.network_document.loading
            || self.network_document.transition.is_some()
            || self.network_close_rx.is_some();
        let form_blocked = busy.then_some("Wait for the current operation to finish.");
        let unavailable = online_controls_blocked(busy, self.online_permitted());
        let access = self.online_networks.active.as_ref().map(|active| {
            (
                active.file.snapshot.access,
                active.revoked,
                active.client.is_some(),
                active.managed_publisher,
            )
        });
        if help.button(
            ui,
            "Online Networks…",
            "Choose whether to join a shared network, open a file, or share a network of your own.",
            form_blocked,
        ) {
            self.online_networks.status = None;
            self.online_networks.dialog = Some(Dialog::new(Screen::Guide));
            ui.close();
        }
        if help.button(
            ui,
            "New Online Network…",
            "Create an empty network on your HTTPS host. Use File → Open Network… to reopen its private admin file.",
            form_blocked,
        ) {
            let mut dialog = Dialog::create_owner();
            self.populate_publisher_form(&mut dialog);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if help.button(
            ui,
            "Open Shared Network…",
            "Paste a view or edit invitation and check the host before connecting.",
            form_blocked,
        ) {
            self.open_shared_network_form();
            ui.close();
        }
        if help.button(
            ui,
            "Publish Local Network…",
            "Put a copy of the local network you have open on a RidgeCast host. You can then share view or edit links. Your local network stays open.",
            form_blocked.or(access.is_some().then_some("This network is already online. To publish a separate network, open a local network first.")),
        ) {
            let mut dialog = Dialog::new(Screen::Publish);
            self.populate_publisher_form(&mut dialog);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if help.button(
            ui,
            "Manage Published Networks…",
            "Open and manage published networks. Connect with the token saved for your host or enter a new one.",
            form_blocked,
        ) {
            self.online_networks.status = None;
            let reconnect = access.is_some_and(|(_, revoked, connected, managed)| {
                managed && (revoked || !connected)
            });
            self.online_networks.dialog = Some(if self.online_networks.published.is_some() && !reconnect {
                Dialog::published()
            } else {
                let mut dialog = Dialog::new(Screen::Connect);
                dialog.host = self.publisher_form_host().to_owned();
                dialog
            });
            ui.close();
        }
        if let Some((access, revoked, connected, managed_publisher)) = access {
            let lost_access = revoked.then(|| recover_access(access));
            let needs_connection = (!connected).then_some(if managed_publisher {
                "Use Reconnect as Publisher… in the status bar."
            } else {
                "This is a copy of a publisher file. Open the network from Manage Published Networks… to connect."
            });
            if help.button(
                ui,
                "Refresh Shared Network",
                "Fetch current shared sites and settings. RidgeCast asks what to do with any unsaved changes first.",
                unavailable.or(lost_access)
                    .or(needs_connection)
                    .or_else(|| self.online_refresh_blocker()),
            ) {
                self.request_online_refresh(ui.ctx());
                ui.close();
            }
            if help.button(
                ui,
                "Manage This Network…",
                "List, create, or revoke invitations for this network, or unpublish it.",
                unavailable.or(lost_access).or(needs_connection)
                    .or((!access.can_manage()).then_some("Guest links grant site access. To manage the network, open its private admin file or use Manage Published Networks… with the publisher token.")),
            ) {
                self.open_online_management(ui.ctx());
                ui.close();
            }
            if help.button(
                ui,
                "Import Sites into Shared Network…",
                "Preview and add sites that use existing shared radio systems and groups.",
                self.online_local_import_blocker(),
            ) {
                self.request_online_local_import(ui.ctx());
                ui.close();
            }
            if help.button(ui, "Update from Local Project…", "Match sites from a local project and preview the changes before applying them to the shared network.", self.online_local_update_blocker()) {
                self.request_online_local_update(ui.ctx());
                ui.close();
            }
        }
    }

    pub(crate) fn show_online_status(&mut self, ui: &mut Ui) {
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let unpublished = self
            .online_networks
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.screen == Screen::Unpublished);
        let access = active.file.snapshot.access;
        let state = if unpublished {
            "Unpublished"
        } else if active.revoked {
            "Access ended"
        } else if self.online_networks.is_saving() {
            "Saving / syncing…"
        } else if active.managed_publisher && active.client.is_none() && self.online_permitted() {
            "Publisher token needed"
        } else {
            match active.sync {
                SyncState::Conflict => "Sync conflict",
                SyncState::AccessEnded => "Access ended",
                SyncState::LocalError => "Working file needs attention",
                SyncState::Invalid => "Edits need attention",
                _ if !self.online_permitted() || active.sync == SyncState::Offline => {
                    if active.pending_shared {
                        "Offline · Changes to sync"
                    } else {
                        "Offline"
                    }
                }
                SyncState::CredentialsRequired if !active.managed_publisher => "Local copy",
                SyncState::CredentialsRequired => "Publisher token needed",
                SyncState::Checking => "Connecting…",
                SyncState::InSync if active.pending_shared => "Changes to sync",
                SyncState::InSync if access == Access::View => "Connected",
                SyncState::InSync => "Your edits uploaded",
                SyncState::Offline => unreachable!(),
            }
        };
        ui.label(format!("{state} · {}", access.label())).on_hover_text(format!(
            "{} on {}. Working file: {}. Choose File → Refresh Shared Network to fetch collaborators’ edits.",
            active.file.snapshot.title, active.file.connection.origin(), active.path.display(),
        ));
        let reconnect =
            active.managed_publisher && (active.client.is_none() || active.revoked) && !unpublished;
        let recovery_hint =
            (active.revoked && !unpublished && !reconnect).then(|| recover_access(access));
        if active.sync == SyncState::Conflict && ui.button("Review Sync Conflict…")
            .on_hover_text("Review which shared sites or settings changed and choose how to apply your draft.")
            .clicked()
        {
            self.online_networks.dialog = Some(Dialog::new(Screen::SyncConflict));
        }
        let permitted = self.online_permitted();
        if !permitted && !unpublished && work_online_button(ui) {
            self.set_work_offline(false);
        }
        let reconnect_blocked = online_controls_blocked(self.online_networks.is_busy(), permitted);
        if reconnect
            && button_with_reason(
                ui,
                reconnect_blocked.is_none(),
                "Reconnect as Publisher…",
                "Use the saved or current publisher token for this working file's host. Your draft stays open.",
                reconnect_blocked.unwrap_or_default(),
            )
        {
            let mut dialog = Dialog::new(Screen::ReconnectPublisher);
            dialog.reconnect_epoch = Some(self.network_document.epoch);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
        }
        if let Some(hint) = recovery_hint {
            ui.small(hint);
        }
        self.online_freshness_ui(ui);
        if let Some(status) = &self.online_networks.status {
            ui.small(status)
                .on_hover_text("Most recent online network operation.");
        }
    }

    pub(crate) fn show_online_dialog(&mut self, ctx: &Context) {
        self.show_online_local_update(ctx);
        let Some(mut dialog) = self.online_networks.dialog.take() else {
            return;
        };
        if (dialog.screen.access_ended() && !self.online_networks.access_ended())
            || dialog
                .reconnect_epoch
                .is_some_and(|epoch| epoch != self.network_document.epoch)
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
        let checking_transition = self.network_document.transition.is_some()
            || self.network_close_rx.is_some()
            || (self.network_document.loading && !busy);
        let local_action_blocked = busy || checking_transition;
        let network_action_reason =
            online_controls_blocked(local_action_blocked, self.online_permitted());
        dialog.discard_sent_secret(busy);
        if dialog.screen == Screen::Publish && !busy {
            self.update_publish_preview(ctx, &mut dialog);
        }
        let mut action = None;
        let mut footer_action = None;
        let mut go_online = false;
        let open_in_flight = matches!(pending, Some(Job::Open { refresh: false, .. }));
        let can_dismiss =
            !checking_transition && !self.show_new_network_confirm && !dialog.screen.access_ended();
        let publisher_notice = self
            .online_networks
            .publisher
            .as_ref()
            .filter(|_| dialog.screen == Screen::Published)
            .and_then(|session| session.notice);
        let status = self.online_networks.status.clone();
        let footer = DialogFooter {
            progress: pending.map(|job| match job {
                Job::Copy => "Saving local copy…",
                Job::OwnerPath => "Preparing the private admin file…",
                Job::ReadOwner => "Reading the selected admin file…",
                Job::Create { .. } => "Creating the online network…",
                Job::ReconnectPublisher => "Verifying publisher access…",
                _ => "Contacting the host…",
            }),
            status: status.as_deref().or(publisher_notice),
            close: can_dismiss.then_some((
                if open_in_flight {
                    "Cancel Open"
                } else if dialog.from_guide {
                    "Back"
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
                if !self.online_permitted() && dialog.screen.uses_host() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Work Offline is on.");
                        go_online = work_online_button(ui);
                    });
                }
                match dialog.screen {
                    Screen::Guide => {
                        action = guide_form(ui, &mut dialog, local_action_blocked.then_some("Wait for the current operation to finish."), self.is_online_network());
                        if matches!(dialog.screen, Screen::CreateOwner | Screen::Publish) {
                            self.populate_publisher_form(&mut dialog);
                        }
                    }
                    Screen::Paste => {
                        ui.heading("Open Shared Network");
                        action = invitation_form(ui, &mut dialog, local_action_blocked, self.online_permitted()).map(Action::Open);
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
                    Screen::OpeningManaged => {
                        ui.heading("Manage This Network");
                        if !busy {
                            ui.label("Choose the network again from File → Manage Published Networks… to retry.");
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
                        ui, &mut dialog, self.online_networks.publisher_client(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::ConnectOwner => {
                        if let Some((file, _)) = &dialog.owner
                            && owner_connect_form(ui, file, busy || checking_transition, self.online_permitted())
                        {
                            action = Some(Action::ConnectOwner);
                        }
                    }
                    Screen::OpenWorking => {
                        if let Some((file, path)) = &dialog.working {
                            ui.heading("Open Online Working File");
                            network_identity(ui, &file.snapshot.title, file.connection.origin(), file.snapshot.access);
                            ui.label("Open the copy saved on this computer. When online, RidgeCast can sync completed edits with this host.");
                            match file.snapshot.access {
                                Access::Admin => ui.label(ADMIN_FILE_WARNING),
                                Access::View | Access::Edit => ui.label("Keep this file private. Anyone with it can use the invitation it contains."),
                                Access::Publisher if is_managed_publisher_file(file, path) => ui.label("RidgeCast can reconnect using the publisher token saved for this host."),
                                Access::Publisher => ui.label("This copy opens locally. To reconnect to the host, open the network from File → Manage Published Networks…"),
                            };
                            if primary_button(ui, !local_action_blocked, "Open Working File", "Open the local working file, including edits waiting to sync.", "Wait for the current operation to finish.") {
                                action = Some(Action::OpenWorking);
                            }
                        }
                    }
                    Screen::Publish | Screen::Connect => action = publisher_form(
                        ui, &mut dialog, self.online_networks.publisher_client(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::ReconnectPublisher => {
                        if let Some(active) = self.online_networks.active.as_ref().filter(|active| active.managed_publisher) {
                            action = reconnect_form(ui, &mut dialog, &active.file.snapshot.title, active.file.connection.origin(), local_action_blocked, self.online_permitted());
                        }
                    }
                    Screen::Published => {
                        let published = self.online_networks.published.as_deref().unwrap_or_default();
                        ui.heading("Published Networks");
                        if let Some(client) = self.online_networks.publisher_client() {
                            labeled_value(ui, "Host", client.origin());
                            labeled_value(ui, "Access", Access::Publisher.label());
                        }
                        if published.is_empty() {
                            ui.label("This host has no published networks.");
                        }
                        if let Some(id) = &dialog.just_published {
                            ui.label("Your network is published and your local network is still open. Open the shared copy to edit it or choose Manage This Network… to create invitations.");
                            if primary_button(ui, network_action_reason.is_none(), "Open Published Copy", "Open the copy you just published. RidgeCast asks what to do with unsaved work before switching.", network_action_reason.unwrap_or_default()) {
                                action = Some(Action::OpenPublished(id.clone(), false));
                            }
                            if button_with_reason(ui, network_action_reason.is_none(), "Manage This Network…", "Open the new shared copy to create invitations or unpublish it. RidgeCast asks what to do with unsaved work before switching.", network_action_reason.unwrap_or_default()) {
                                action = Some(Action::OpenPublished(id.clone(), true));
                            }
                            ui.separator();
                        } else if !published.is_empty() {
                            ui.label("Open a network to edit its sites, or manage its invitations and publication.");
                        }
                        for network in published {
                            ui.push_id(network.id.as_str(), |ui| {
                                let name = if published.iter().any(|other| network.id != other.id && network.title == other.title) {
                                    let short_id = network.id.split_once('-').map_or(network.id.as_str(), |(head, _)| head);
                                    format!("{} · {short_id}", network.title)
                                } else {
                                    network.title.clone()
                                };
                                ui.label(name).on_hover_text(format!("Network ID {}", network.id));
                                ui.horizontal_wrapped(|ui| {
                                    if button_with_reason(ui, network_action_reason.is_none(), "Open Network", "Open this network in its publisher working file.", network_action_reason.unwrap_or_default()) {
                                        action = Some(Action::OpenPublished(network.id.clone(), false));
                                    }
                                    if button_with_reason(ui, network_action_reason.is_none(), "Manage This Network…", "Open this network and manage its invitations or publication.", network_action_reason.unwrap_or_default()) {
                                        action = Some(Action::OpenPublished(network.id.clone(), true));
                                    }
                                });
                                if network.id != published.last().map_or("", |last| last.id.as_str()) {
                                    ui.separator();
                                }
                            });
                        }
                        if button_with_reason(ui, !local_action_blocked, "Change or Refresh Host…", "Refresh this host's list or connect to another host with its publisher token.", "Wait for the current operation to finish.") {
                            dialog = Dialog::new(Screen::Connect);
                            if let Some(client) = self.online_networks.publisher_client() {
                                dialog.host = client.origin().to_owned();
                            }
                        }
                    }
                    Screen::Share => {
                        ui.heading("Manage This Network");
                        let access_blocked = if let Some(active) = &self.online_networks.active {
                            network_identity(ui, &active.file.snapshot.title, active.file.connection.origin(), active.file.snapshot.access);
                            if active.revoked && active.managed_publisher {
                                Some("Close this dialog and use Reconnect as Publisher… in the status bar.")
                            } else if active.revoked {
                                Some(recover_access(active.file.snapshot.access))
                            } else if active.client.is_none() {
                                Some("Reconnect this working file to manage the network.")
                            } else {
                                None
                            }
                        } else {
                            Some("Open the online network before managing its invitations.")
                        };
                        action = manage_invites_form(
                            ui, &mut dialog, self.online_networks.invite_list_loaded
                                .then_some(self.online_networks.invites.as_slice()),
                            busy || checking_transition, self.online_permitted(),
                            access_blocked,
                        );
                    }
                    Screen::SyncConflict => {
                        self.online_conflict_ui(ui, &mut dialog.conflict_review);
                    }
                    Screen::Unpublished => {
                        ui.heading("Network Unpublished");
                        ui.label("The host removed this network and ended its invitations. The working file remains available offline. Export a standalone copy if you want to keep editing it.");
                        if button_with_reason(ui, !local_action_blocked, "Export Local Copy…",
                            "Save the open network in a separate file that you can open offline.", "Wait for the current operation to finish.") {
                            action = Some(Action::CopyLocal);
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
            .or(go_online.then_some(Action::TurnOffOffline))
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
            Some(Action::Close) if dialog.from_guide => {
                self.online_networks.status = None;
                self.online_networks.dialog = Some(Dialog::new(Screen::Guide));
            }
            Some(Action::OpenFile) => self.request_open_network(ctx, None),
            Some(Action::Close | Action::CloseWithoutCopying) => {
                if open_in_flight {
                    self.cancel_online_open();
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
            Some(Action::OpenPublished(id, manage)) => {
                if let Some(client) = self.online_networks.publisher_client().cloned() {
                    if manage
                        && self.online_networks.active.as_ref().is_some_and(|active| {
                            active.managed_publisher
                                && !active.revoked
                                && active.client.is_some()
                                && active.file.connection.id() == id
                                && active.file.connection.origin() == client.origin()
                        })
                    {
                        self.open_online_management(ctx);
                    } else {
                        self.request_document_transition(
                            ctx,
                            DocumentTransition::Online(OnlineTarget::Publisher(client, id, manage)),
                        );
                    }
                }
            }
            Some(Action::TurnOffOffline) => self.set_work_offline(false),
            Some(Action::ConnectOwner) => {
                if let Some((file, path)) = dialog.owner.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Admin { file, path }),
                    );
                }
            }
            Some(Action::OpenWorking) => {
                if let Some((file, path)) = dialog.working.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Working { file, path }),
                    );
                }
            }
            Some(Action::ReconnectPublisher) => self.request_publisher_reconnect(ctx, dialog),
            Some(Action::PublishWithAdmin(origin)) => self.request_publish_with_admin_file(
                ctx,
                origin,
                dialog.title.trim().to_owned(),
                dialog.secret.clone(),
                dialog.included_fields.clone(),
            ),
            Some(Action::CreateOwner(origin)) => self.request_create_online_network(
                ctx,
                origin,
                dialog.title.trim().to_owned(),
                dialog.secret.clone(),
                dialog.owner.clone(),
            ),
            Some(Action::Publish | Action::Connect) if self.start_online_action() => {
                let host = dialog.host.trim().to_owned();
                let session = self.online_networks.publisher.clone();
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
                            let credential = PublisherCredential::resolve(&host, token, session)?;
                            let client = &credential.client;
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
                                    credential.remember_verified(),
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
                                Ok(Reply::Publisher(credential.remember_verified(), networks))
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

    fn request_publisher_reconnect(&mut self, ctx: &Context, dialog: &mut Dialog) {
        if dialog.reconnect_epoch != Some(self.network_document.epoch) {
            return;
        }
        let Some(active) = self
            .online_networks
            .active
            .as_ref()
            .filter(|active| active.managed_publisher)
        else {
            return;
        };
        let origin = active.file.connection.origin().to_owned();
        let network = active.file.connection.id().to_owned();
        if !self.start_online_action() {
            return;
        }
        let token = dialog.secret.clone();
        let session = self.online_networks.publisher.clone();
        let submitting = (!token.is_empty()).then(|| Arc::new(AtomicBool::new(false)));
        dialog.submitting_secret = submitting.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::ReconnectPublisher,
            move || {
                let result = (|| {
                    let credential = PublisherCredential::resolve(&origin, token, session)?;
                    let snapshot = credential.client.open(&network);
                    if !matches!(snapshot, Err(OnlineError::Offline))
                        && let Some(sent) = &submitting
                    {
                        sent.store(true, Ordering::Release);
                    }
                    let snapshot = snapshot?;
                    Ok(Reply::PublisherReconnected(
                        credential.remember_verified(),
                        Box::new(snapshot),
                    ))
                })();
                result.unwrap_or_else(Reply::Failed)
            },
        );
    }

    fn request_invites(&mut self, ctx: &Context, action: Option<InviteAction>) {
        if !self.start_online_action() {
            return;
        }
        let Some(active) = self
            .online_networks
            .active
            .as_ref()
            .filter(|active| !active.revoked && active.file.snapshot.access.can_manage())
        else {
            return;
        };
        let id = active.file.snapshot.id.clone();
        let Some(client) = active.client.clone() else {
            return;
        };
        let outcome_help = match &action {
            Some(InviteAction::Create { .. }) => Some(
                "An invitation may have been created. Refresh the list before trying again. Revoke any new invitation whose link you could not copy.",
            ),
            Some(InviteAction::Revoke(_)) => {
                Some("The invitation may have been revoked. Refresh the list to check.")
            }
            Some(InviteAction::Unpublish) => Some(
                "The network may have been unpublished. Check File → Manage Published Networks… or ask the host operator to verify.",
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
        painted_text_position(&initial, "https://mesh.example.org:8443");
        painted_text_position(&initial, "Administrator");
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
                    action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true, None);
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
                    action = manage_invites_form(ui, &mut dialog, invites, false, true, None);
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
                        None,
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
                manage_invites_form(ui, dialog, Some(&[]), false, true, None);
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
                |ui| action = manage_invites_form(ui, &mut dialog, Some(&[]), false, true, None),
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
        assert!(text.contains(&"Connected as publisher"));
        assert!(text.contains(&"https://mesh.example.org"));
        assert!(text.iter().any(|text| text.contains("Site code · 2 sites")));
        assert!(!text.iter().any(|text| text.contains(&secret)));
    }

    #[test]
    fn publisher_form_allows_connecting_with_a_saved_token() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::Connect);
        dialog.host = "https://mesh.example.org".into();
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            publisher_form(ui, &mut dialog, None, false, true);
        });
        let rendered_text = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.text()),
            _ => None,
        });
        let text: Vec<_> = rendered_text.collect();
        assert!(
            text.iter()
                .any(|line| line.contains("Leave blank to use a saved token"))
        );
        assert!(
            !text
                .iter()
                .any(|line| line.contains("Enter the host's 64-character"))
        );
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
        let mut dialog = Dialog::new(Screen::Paste);
        dialog.secret = Zeroizing::new(format!(
            "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{token}"
        ));
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            assert!(invitation_form(ui, &mut dialog, false, true).is_none());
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
                .any(|text| text.contains("https://mesh.example.org"))
        );
        assert!(
            text.iter()
                .any(|text| text.contains("Paste Invitation from Clipboard"))
        );
        assert!(text.iter().any(|text| text.contains("Open Network")));
        assert!(!text.iter().any(|text| text.contains(&token)));
        let state =
            egui::TextEdit::load_state(&ctx, egui::Id::new("ridgecast_online_guest_invitation"))
                .expect("invitation widget state");
        let empty = egui::text::CCursorRange::one(egui::text::CCursor::new(0));
        assert!(!state.undoer().has_undo(&(empty, String::new())));
    }

    fn deliver_clipboard(dialog: &mut Dialog, value: Option<&str>, revision: u64) {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(
                value
                    .map(|value| Zeroizing::new(value.to_owned()))
                    .ok_or_else(|| CLIPBOARD_UNAVAILABLE.to_owned()),
            )
            .unwrap();
        dialog.clipboard.pending = Some(ClipboardRead { revision, receiver });
    }

    #[test]
    fn clipboard_text_requires_the_same_valid_invitation_and_explicit_open() {
        let token = "a1".repeat(32);
        let invitation = format!(
            "https://mesh.example.org:8443/v1/networks/00000000-0000-4000-8000-000000000001#{token}"
        );
        for (clipboard, valid) in [
            (None, false),
            (Some("ordinary text"), false),
            (
                Some("https://mesh.example.org/v1/networks/incomplete#bad"),
                false,
            ),
            (Some(invitation.as_str()), true),
        ] {
            let ctx = Context::default();
            let mut dialog = Dialog::new(Screen::Paste);
            deliver_clipboard(&mut dialog, clipboard, 0);
            let mut render = |events| {
                let mut open = None;
                let output = ctx.run_test_frame(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        open = invitation_form(ui, &mut dialog, false, true);
                    },
                );
                (output, open)
            };
            let (initial, open) = render(Vec::new());
            assert!(open.is_none());
            if valid {
                painted_text_position(&initial, "https://mesh.example.org:8443");
            } else if clipboard.is_some() {
                painted_text_position(
                    &initial,
                    "Paste a complete RidgeCast invitation link, including its access token.",
                );
            } else {
                painted_text_position(
                    &initial,
                    "No text could be read from the clipboard. Paste the invitation into the field directly.",
                );
            }
            let (_, opened) = render(click_at(painted_text_position(&initial, "Open Network")));
            assert_eq!(opened.is_some(), valid);
        }
    }

    #[test]
    fn clipboard_reply_preserves_newer_keyboard_input() {
        let mut dialog = Dialog::new(Screen::Paste);
        deliver_clipboard(&mut dialog, Some("previous clipboard text"), 0);
        dialog.clipboard.revision = 1;
        dialog.secret = Zeroizing::new("newer keyboard input".to_owned());
        dialog.clipboard.poll(&mut dialog.secret);
        assert_eq!(dialog.secret.as_str(), "newer keyboard input");
        assert!(dialog.clipboard.pending.is_none());
    }

    #[test]
    fn publisher_reconnect_requires_a_click_and_pins_the_visible_host() {
        let ctx = Context::default();
        let mut dialog = Dialog::new(Screen::ReconnectPublisher);
        let mut render = |events, permitted| {
            let mut result = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    result = reconnect_form(
                        ui,
                        &mut dialog,
                        "Hilltop",
                        "https://mesh.example.org:8443",
                        false,
                        permitted,
                    );
                },
            );
            (output, result)
        };
        let (initial, action) = render(Vec::new(), false);
        assert!(action.is_none());
        painted_text_position(&initial, "Hilltop");
        painted_text_position(&initial, "https://mesh.example.org:8443");
        painted_text_position(&initial, "Publisher");
        let click = click_at(painted_text_position(&initial, "Reconnect"));
        assert!(render(click.clone(), false).1.is_none());
        assert!(render(Vec::new(), true).1.is_none());
        assert!(matches!(
            render(click, true).1,
            Some(Action::ReconnectPublisher)
        ));
    }

    #[test]
    fn offline_invitation_button_explains_how_to_enable_it_in_both_levels() {
        use crate::app::InterfaceLevel;
        use crate::app::ui::interface_level;
        for level in [InterfaceLevel::Basic, InterfaceLevel::Advanced] {
            let ctx = Context::default();
            let mut dialog = Dialog::new(Screen::Paste);
            dialog.secret = Zeroizing::new(format!(
                "https://mesh.example.org/v1/networks/00000000-0000-4000-8000-000000000001#{}",
                "a1".repeat(32)
            ));
            let mut frame = |time, events| {
                ctx.run_test_frame(
                    egui::RawInput {
                        time: Some(time),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        interface_level::with_level(level, || {
                            assert!(invitation_form(ui, &mut dialog, false, false).is_none());
                        });
                    },
                )
            };
            let first = frame(0.0, Vec::new());
            let button = painted_text_position(&first, "Open Network");
            frame(0.5, vec![egui::Event::PointerMoved(button)]);
            // The first tooltip pass measures the popup before painting it.
            frame(1.5, Vec::new());
            let hovered = frame(2.0, Vec::new());
            painted_text_position(
                &hovered,
                "Choose Turn Off Work Offline to contact the host.",
            );
        }
    }

    #[test]
    fn guide_routes_all_four_choices_at_narrow_width_in_both_levels() {
        use crate::app::InterfaceLevel;
        use crate::app::ui::interface_level;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(265.0, 250.0));
        for level in [InterfaceLevel::Basic, InterfaceLevel::Advanced] {
            for (label, target) in [
                ("Join a network", Screen::Paste),
                ("Open a file", Screen::Guide),
                ("Start a shared network", Screen::CreateOwner),
                ("Share the project I have open", Screen::Publish),
            ] {
                let ctx = Context::default();
                let mut dialog = Dialog::new(Screen::Guide);
                let mut render = |events| {
                    let mut action = None;
                    let output = ctx.run_test_frame(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events,
                            ..Default::default()
                        },
                        |ui| {
                            interface_level::with_level(level, || {
                                action = guide_form(ui, &mut dialog, None, false);
                            });
                        },
                    );
                    (output, action)
                };
                let (initial, action) = render(Vec::new());
                assert!(action.is_none());
                let point = painted_text_position(&initial, label);
                assert!(screen.contains(point));
                let (_, action) = render(click_at(point));
                assert_eq!(
                    matches!(action, Some(Action::OpenFile)),
                    target == Screen::Guide
                );
                assert!(dialog.screen == target);
                assert_eq!(dialog.from_guide, target != Screen::Guide);
            }
        }
    }
}
