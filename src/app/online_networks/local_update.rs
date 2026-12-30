//! Preview and apply site changes from a local project without replacing an online network.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use egui::{Context, Ui};

use crate::app::NetworkCommand;
use crate::app::online_api::MAX_NODES;
use crate::graph::models::{NodeId, NodeProfile, SystemProfile};

use super::{Access, MeshNetwork, RidgeCastApp, SharedData, Snapshot, copy_local_node_fields};

const MAX_TABLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PASTED_TABLE_BYTES: usize = 256 * 1024;
const MAX_ATTRIBUTE_CHOICES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Import,
    Update,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Self::Import => "Import Sites into Shared Network",
            Self::Update => "Update from Local Project",
        }
    }
}

#[derive(Clone)]
enum SiteChange {
    Add(Box<NodeProfile>),
    Update(Box<NodeProfile>),
    Remove(NodeId),
}

#[derive(Clone)]
struct ReviewRow {
    label: String,
    details: String,
    fields: Vec<FieldChange>,
    selected: bool,
    change: SiteChange,
}

#[derive(Clone)]
struct FieldChange {
    name: String,
    before: String,
    after: String,
    custom: bool,
}

fn display_field(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => "Inherited or unset".into(),
        Some(serde_json::Value::String(value)) => value.clone(),
        Some(value) => value.to_string(),
    }
}

fn review_fields(
    before: Option<&NodeProfile>,
    after: &NodeProfile,
) -> Result<Vec<FieldChange>, String> {
    let defaults = NodeProfile::default();
    let previous = before.unwrap_or(&defaults);
    let old = serde_json::to_value(previous).map_err(|_| "Could not preview the current site.")?;
    let new = serde_json::to_value(after).map_err(|_| "Could not preview the incoming site.")?;
    let old = old
        .as_object()
        .ok_or("Could not preview the current site.")?;
    let new = new
        .as_object()
        .ok_or("Could not preview the incoming site.")?;
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    let mut fields = Vec::new();
    for key in keys {
        if matches!(
            key.as_str(),
            "id" | "attributes"
                | "external_key"
                | "coverage_range_m"
                | "coverage_resolution_m"
                | "coverage_angular_resolution_deg"
                | "range_circles"
                | "planning_origin"
        ) {
            continue;
        }
        let prior = old.get(key);
        let next = new.get(key);
        if prior != next {
            let name = match key.as_str() {
                "lat" => "Latitude".into(),
                "lon" => "Longitude".into(),
                "tx_power_dbm" => "Transmit power (dBm)".into(),
                "rx_sensitivity_dbm" => "Receiver sensitivity (dBm)".into(),
                "antenna_height_agl" => "Antenna height (m)".into(),
                "system_id" => "Radio system".into(),
                "antenna_azimuth_target_id" => "Antenna target site ID".into(),
                _ => key.replace('_', " "),
            };
            fields.push(FieldChange {
                name,
                before: display_field(prior),
                after: display_field(next),
                custom: false,
            });
        }
    }
    for (name, value) in &after.attributes {
        let prior = previous.attributes.get(name);
        if prior != Some(value) {
            fields.push(FieldChange {
                name: name.clone(),
                before: prior.cloned().unwrap_or_else(|| "Absent".into()),
                after: value.clone(),
                custom: true,
            });
        }
    }
    Ok(fields)
}

#[derive(Clone, Default)]
struct Review {
    rows: Vec<ReviewRow>,
    skipped: Vec<String>,
    attributes: BTreeMap<String, bool>,
    other_attributes: bool,
}

impl Review {
    fn apply(self, mut mesh: MeshNetwork) -> Result<(MeshNetwork, NetworkCommand), String> {
        let mut adds = Vec::new();
        let mut updates = Vec::new();
        let mut removals = Vec::new();
        let mut removed_ids = BTreeSet::new();
        let mut changed_ids = BTreeSet::new();
        for row in self.rows.into_iter().filter(|row| row.selected) {
            let mut node = match row.change {
                SiteChange::Add(node) | SiteChange::Update(node) => *node,
                SiteChange::Remove(id) => {
                    let node = mesh
                        .get_node(id)
                        .ok_or("A selected site is no longer present.")?;
                    removed_ids.insert(id);
                    removals.push((node.clone(), Vec::new()));
                    continue;
                }
            };
            node.attributes
                .retain(|key, _| self.attributes.get(key) == Some(&true));
            if let Some(previous) = mesh.get_node(node.id) {
                let mut combined = previous.attributes.clone();
                combined.extend(std::mem::take(&mut node.attributes));
                node.attributes = combined;
                if *previous != node {
                    changed_ids.insert(node.id);
                    updates.push((previous.clone(), node));
                }
            } else {
                changed_ids.insert(node.id);
                adds.push(node);
            }
        }
        for (node, links) in &mut removals {
            let (incoming, outgoing) = mesh.get_node_links(node.id);
            // Save a link between two removed sites once, on its source site.
            links.extend(
                incoming
                    .into_iter()
                    .filter(|link| !removed_ids.contains(&link.source_id)),
            );
            links.extend(outgoing);
        }
        for (node, _) in &removals {
            mesh.remove_node(node.id);
        }
        for node in &adds {
            mesh.add_node(node.clone());
            mesh.next_node_id = mesh.next_node_id.max(node.id.saturating_add(1));
        }
        for (_, node) in &updates {
            mesh.update_node(node.id, node.clone());
        }
        let mut commands = Vec::new();
        if !adds.is_empty() {
            commands.push(NetworkCommand::MultipleNodesAdded(adds));
        }
        if !updates.is_empty() {
            commands.push(NetworkCommand::MultipleNodesEdited(updates));
        }
        if !removals.is_empty() {
            commands.push(NetworkCommand::MultipleNodesRemoved(removals));
        }
        if commands.is_empty() {
            return Err(
                "The selection contains no changes. Select a site or a custom field to apply."
                    .into(),
            );
        }
        for node in mesh.nodes() {
            if let Some(target) = node.antenna_azimuth_target_id
                && mesh.get_node(target).is_none()
                && (removed_ids.contains(&target) || changed_ids.contains(&node.id))
            {
                return Err(format!(
                    "{} aims its antenna at a missing site. Include its target in the selection or keep the target in the network.",
                    site_name(node)
                ));
            }
        }
        if let Some(system) = mesh.systems.values().find(|system| {
            system
                .antenna_azimuth_target_id
                .is_some_and(|target| removed_ids.contains(&target))
        }) {
            return Err(format!(
                "The {} radio system aims at a site selected for removal. Keep that site or change the system's aim before importing.",
                system.name
            ));
        }
        Ok((mesh, NetworkCommand::Compound(commands)))
    }
}

fn site_name(node: &NodeProfile) -> String {
    if node.name.trim().is_empty() {
        format!("Site #{}", node.id)
    } else {
        node.name.chars().take(120).collect()
    }
}

fn index_names(mesh: &MeshNetwork) -> HashMap<&str, Option<&NodeProfile>> {
    let mut names = HashMap::new();
    for node in mesh.nodes() {
        names
            .entry(node.name.trim())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(node));
    }
    names
}

fn compatible_catalog(node: &NodeProfile, source: &MeshNetwork, current: &MeshNetwork) -> bool {
    let system_matches = node.system_id.as_deref().is_none_or(|id| {
        let source = source
            .systems
            .get(id)
            .or_else(|| SystemProfile::builtin_by_id(id));
        source.is_some() && current.systems.get(id) == source
    });
    system_matches
        && node.groups.iter().all(|id| {
            source.groups.get(id).is_some_and(|group| {
                current
                    .groups
                    .get(id)
                    .is_some_and(|existing| group.name == existing.name)
            })
        })
}

fn make_review(
    current: &MeshNetwork,
    source: MeshNetwork,
    coordinates_only: bool,
    mode: Mode,
) -> Result<Review, String> {
    if source.node_count() == 0 || source.node_count() > MAX_NODES {
        return Err(format!(
            "Select a source with between 1 and {MAX_NODES} sites."
        ));
    }
    let incoming_names = index_names(&source);
    let current_names = index_names(current);
    let mut next_id = current.next_node_id;
    let mut review = Review::default();
    let mut source_to_destination = HashMap::new();
    let mut candidates = Vec::new();
    let mut source_sites: Vec<_> = source.nodes().collect();
    source_sites.sort_by_key(|node| node.id);
    for node in source_sites {
        let name = node.name.trim();
        let previous = current_names.get(name).copied();
        let issue = if name.is_empty() {
            Some("It needs a name before it can be matched.")
        } else if incoming_names.get(name) == Some(&None) || previous == Some(None) {
            Some("This name is used by more than one site.")
        } else if !coordinates_only && !compatible_catalog(node, &source, current) {
            Some("Its system or group does not match the shared catalog.")
        } else {
            None
        };
        if let Some(issue) = issue {
            review.skipped.push(format!("{}: {issue}", site_name(node)));
            continue;
        }

        let previous = previous.flatten();
        let id = match previous {
            Some(previous) => previous.id,
            None => {
                let id = next_id;
                next_id = next_id
                    .checked_add(1)
                    .ok_or("This network cannot allocate any more site IDs.")?;
                id
            }
        };
        source_to_destination.insert(node.id, id);
        candidates.push((node, id, previous));
    }

    for (incoming, id, previous) in candidates {
        if previous.is_some() && mode == Mode::Import {
            review.skipped.push(format!(
                "{}: A site with this name already exists.",
                site_name(incoming)
            ));
            continue;
        }
        let mut node = if coordinates_only && let Some(previous) = previous {
            let mut position = previous.clone();
            position.lat = incoming.lat;
            position.lon = incoming.lon;
            position.attributes = incoming.attributes.clone();
            position
        } else {
            let mut node = incoming.clone();
            let target = node.antenna_azimuth_target_id;
            node.antenna_azimuth_target_id =
                target.and_then(|target| source_to_destination.get(&target).copied());
            if target.is_some() && node.antenna_azimuth_target_id.is_none() {
                review.skipped.push(format!(
                    "{}: Its antenna target could not be matched.",
                    site_name(incoming)
                ));
                continue;
            }
            copy_local_node_fields(&mut node, previous.unwrap_or(&NodeProfile::default()));
            node
        };
        node.id = id;
        for field in &node.attributes {
            if review.attributes.len() < MAX_ATTRIBUTE_CHOICES {
                review.attributes.entry(field.0.clone()).or_insert(false);
            } else if !review.attributes.contains_key(field.0) {
                review.other_attributes = true;
            }
        }
        let location = format!("{:.5}, {:.5}", node.lat, node.lon);
        let fields = review_fields(previous, &node)?;
        let (label, details, change) = if let Some(previous) = previous {
            if fields.is_empty() {
                continue;
            }
            (
                format!("Update {}", site_name(previous)),
                format!(
                    "Site #{} · {:.5}, {:.5} → {location}",
                    previous.id, previous.lat, previous.lon
                ),
                SiteChange::Update(Box::new(node)),
            )
        } else {
            (
                format!("Add {}", site_name(&node)),
                location,
                SiteChange::Add(Box::new(node)),
            )
        };
        review.rows.push(ReviewRow {
            label,
            details,
            fields,
            change,
            selected: previous.is_none(),
        });
    }
    if mode == Mode::Update {
        for site in current.nodes() {
            let name = site.name.trim();
            if !name.is_empty()
                && !incoming_names.contains_key(name)
                && current_names.get(name) != Some(&None)
            {
                review.rows.push(ReviewRow {
                    label: format!("Remove {}", site_name(site)),
                    details: format!("Site #{} is absent from the source. Checking this removes it for every invitee.", site.id),
                    fields: Vec::new(),
                    selected: false,
                    change: SiteChange::Remove(site.id),
                });
            }
        }
    }
    Ok(review)
}

fn read_coordinates(text: &str) -> Result<MeshNetwork, String> {
    if text.len() > MAX_TABLE_BYTES {
        return Err("Use a site table smaller than 4 MiB.".into());
    }
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(
            if text
                .lines()
                .next()
                .is_some_and(|header| header.contains('\t'))
            {
                b'\t'
            } else {
                b','
            },
        )
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|error| format!("Could not read the table header: {error}"))?
        .clone();
    let field = |names: &[&str]| {
        let mut matching = headers.iter().enumerate().filter(|(_, header)| {
            names
                .iter()
                .any(|name| header.trim().eq_ignore_ascii_case(name))
        });
        let first = matching.next().map(|(index, _)| index);
        first.filter(|_| matching.next().is_none())
    };
    let columns = (
        field(&["name", "site"]).ok_or("Use exactly one Name column.")?,
        field(&["latitude", "lat"]).ok_or("Use exactly one Latitude column.")?,
        field(&["longitude", "lon", "lng"]).ok_or("Use exactly one Longitude column.")?,
    );
    let extras: Vec<_> = headers
        .iter()
        .map(str::trim)
        .enumerate()
        .filter(|(index, name)| {
            !name.is_empty() && ![columns.0, columns.1, columns.2].contains(index)
        })
        .collect();
    if extras
        .iter()
        .map(|(_, name)| name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>()
        .len()
        != extras.len()
    {
        return Err("Give each custom field a distinct column name.".into());
    }
    let mut mesh = MeshNetwork::new();
    for (index, row) in reader.records().enumerate() {
        if index >= MAX_NODES {
            return Err(format!("Use a table with at most {MAX_NODES} sites."));
        }
        let row =
            row.map_err(|error| format!("Could not read table row {}: {error}", index + 2))?;
        let coordinate = |index| {
            row.get(index)
                .and_then(|value| value.trim().parse::<f64>().ok())
        };
        let (Some(lat), Some(lon)) = (coordinate(columns.1), coordinate(columns.2)) else {
            return Err(format!(
                "Enter latitude and longitude in decimal degrees on row {}.",
                index + 2
            ));
        };
        if crate::headless::query::validate_coordinate(lat, lon).is_err() {
            return Err(format!(
                "Coordinates on row {} are out of range.",
                index + 2
            ));
        }
        mesh.add_node(NodeProfile {
            id: (index + 1) as NodeId,
            name: row[columns.0].trim().to_owned(),
            lat,
            lon,
            attributes: extras
                .iter()
                .map(|(index, key)| ((*key).to_owned(), row[*index].to_owned()))
                .collect(),
            ..Default::default()
        });
    }
    Ok(mesh)
}

fn read_source(path: &Path) -> Result<(MeshNetwork, bool), String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let table = matches!(extension.as_str(), "csv" | "tsv");
    if !table && !matches!(extension.as_str(), "json" | "yaml" | "yml" | "ridgecast") {
        return Err(
            "Choose a local RidgeCast JSON or YAML project or a CSV or TSV site table.".into(),
        );
    }
    let limit = if table {
        MAX_TABLE_BYTES as u64
    } else {
        crate::network_file::MAX_NETWORK_FILE_BYTES
    };
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_string(&mut text))
        .map_err(|error| format!("Could not read the selected file: {error}"))?;
    if text.len() as u64 > limit {
        return Err("The selected file exceeds the import size limit.".into());
    }
    if table {
        read_coordinates(&text).map(|mesh| (mesh, true))
    } else {
        // Parse the project without resolving any external overlay references.
        crate::network_file::deserialize_network_state(&text, extension == "json")
            .map(|(mesh, _)| (mesh, false))
    }
}

#[derive(Default)]
pub(super) struct LocalUpdate {
    dialog: Option<UpdateDialog>,
}

impl LocalUpdate {
    pub(super) fn is_open(&self) -> bool {
        self.dialog.is_some()
    }
}

struct UpdateStamp {
    epoch: u64,
    revision: u64,
    path: PathBuf,
    snapshot: Arc<Snapshot>,
}

struct UpdateDialog {
    mode: Mode,
    source_text: String,
    review: Option<Review>,
    stamp: Option<UpdateStamp>,
    pending: Option<mpsc::Receiver<Result<UpdateResult, String>>>,
    error: Option<String>,
}

enum UpdateResult {
    Cancelled,
    Reviewed(Review),
    Applied(Box<(MeshNetwork, NetworkCommand)>),
}

enum UpdateAction {
    Browse,
    FromTable,
    Apply,
    Back,
    Close,
}

impl UpdateDialog {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            source_text: String::new(),
            review: None,
            stamp: None,
            pending: None,
            error: None,
        }
    }

    fn spawn(
        &mut self,
        ctx: &Context,
        operation: impl FnOnce() -> Result<UpdateResult, String> + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        self.error = None;
        self.pending = Some(receiver);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(operation());
            ctx.request_repaint();
        });
    }
}

fn update_button(ui: &mut Ui, label: &str, hint: &str, blocker: Option<&str>) -> bool {
    ui.add_enabled(blocker.is_none(), egui::Button::new(label))
        .on_hover_text(hint)
        .on_disabled_hover_text(blocker.unwrap_or_default())
        .clicked()
}

fn review_ui(ui: &mut Ui, review: &mut Review, mode: Mode, busy: bool) {
    ui.label(match mode {
        Mode::Import => "Review the sites to add. Existing shared sites stay as they are.",
        Mode::Update => "Sites are matched by a unique name, with matching capitalization. Existing site IDs and invitation links stay the same.",
    });
    if review.rows.is_empty() {
        ui.label("No site changes are available from this source.");
    }
    if !review.attributes.is_empty() {
        ui.collapsing("Custom fields to share", |ui| {
            ui.label("Choose which incoming fields invitees may read. Existing values are kept unless you select a field with a replacement value.");
            for (name, selected) in &mut review.attributes {
                ui.add_enabled(!busy, egui::Checkbox::new(selected, name.as_str()))
                    .on_hover_text("Share incoming values for this field on the sites you select.")
                    .on_disabled_hover_text("Wait while RidgeCast validates the selected changes.");
            }
            if review.other_attributes {
                ui.label("Additional fields beyond the review limit stay in the source project.");
            }
        }).header_response.on_hover_text("Choose the source fields to include. All are left out until you select them.");
    }
    if mode == Mode::Update
        && review
            .rows
            .iter()
            .any(|row| matches!(row.change, SiteChange::Update(_)))
    {
        ui.label("Expand a site's field changes before selecting an update. Removals must be selected individually.");
        if update_button(
            ui,
            "Select All Site Updates",
            "Select every proposed update to an existing site. This keeps existing removal choices as they are.",
            busy.then_some("Wait while RidgeCast validates the selected changes."),
        ) {
            for row in &mut review.rows {
                if matches!(row.change, SiteChange::Update(_)) {
                    row.selected = true;
                }
            }
        }
    }
    let attributes = &review.attributes;
    for (index, row) in review.rows.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.add_enabled(!busy, egui::Checkbox::new(&mut row.selected, &row.label))
                .on_hover_text(&row.details)
                .on_disabled_hover_text("Wait while RidgeCast validates the selected changes.");
            ui.weak(&row.details);
            if !row.fields.is_empty() {
                ui.collapsing("Review field changes", |ui| {
                    for field in &row.fields {
                        ui.strong(if field.custom { format!("Custom field: {}", field.name) } else { field.name.clone() });
                        ui.label(format!("Current  {}", field.before));
                        ui.label(format!("From source  {}", field.after));
                        if field.custom && attributes.get(&field.name) != Some(&true) {
                            ui.weak("Left out unless you choose this custom field.");
                        }
                    }
                }).header_response.on_hover_text("See the current and incoming values, including radio settings and the effect of custom field choices.");
            }
        });
    }
    if !review.skipped.is_empty() {
        ui.collapsing(format!("{} sites skipped", review.skipped.len()), |ui| {
            for reason in &review.skipped {
                ui.label(reason);
            }
        })
        .header_response
        .on_hover_text("See why each skipped site cannot be applied from this source.");
    }
}

impl RidgeCastApp {
    fn local_update_blocker(&self, mode: Mode) -> Option<&'static str> {
        let Some(active) = self.online_networks.active.as_ref() else {
            return Some("Open a shared network first.");
        };
        if active.revoked {
            return Some("Reconnect to the host or open a new invitation to edit this network.");
        }
        if active.file.snapshot.access == Access::View {
            return Some("Open this network with an edit link or as a manager to add sites.");
        }
        if active.file.snapshot.access == Access::Publisher && !active.managed_publisher {
            return Some("Open RidgeCast's connected working file from Manage Published Networks.");
        }
        if mode == Mode::Update && !active.file.snapshot.access.can_manage() {
            return Some(
                "Open this network as administrator or publisher to update existing sites from a project.",
            );
        }
        if self.online_networks.is_busy()
            || self.network_document.loading
            || self.network_document.transition.is_some()
        {
            return Some("Wait for the current network operation to finish.");
        }
        if active.file.sync_blocked {
            return Some("Review the sync conflict before importing site changes.");
        }
        if self.node_edit.editing_node.is_some()
            || self.node_edit.bulk_editing_nodes.is_some()
            || self.dragging_node.is_some()
        {
            return Some("Finish the open site edit or drag before importing changes.");
        }
        if mode == Mode::Update {
            if !self.online_permitted() || active.client.is_none() {
                return Some(
                    "Connect to the host and turn off Work Offline to update the shared network.",
                );
            }
            if active.pending_shared || active.file.prepared.is_some() {
                return Some(
                    "Wait for your current site changes to reach the host before updating from a project.",
                );
            }
        }
        None
    }

    pub(crate) fn online_local_import_blocker(&self) -> Option<&'static str> {
        self.local_update_blocker(Mode::Import)
    }

    pub(super) fn online_local_update_blocker(&self) -> Option<&'static str> {
        self.local_update_blocker(Mode::Update)
    }

    pub(crate) fn request_online_local_import(&mut self, ctx: &Context) {
        self.request_local_update_dialog(ctx, Mode::Import);
    }

    pub(super) fn request_online_local_update(&mut self, ctx: &Context) {
        self.request_local_update_dialog(ctx, Mode::Update);
    }

    fn request_local_update_dialog(&mut self, ctx: &Context, mode: Mode) {
        if self.local_update_blocker(mode).is_none()
            && self.online_networks.local_update.dialog.is_none()
        {
            self.online_networks.local_update.dialog = Some(UpdateDialog::new(mode));
            ctx.request_repaint();
        }
    }

    fn current_update_stamp(&self) -> Option<UpdateStamp> {
        let active = self.online_networks.active.as_ref()?;
        Some(UpdateStamp {
            epoch: self.network_document.epoch,
            revision: self.network_document.authored_revision(),
            path: active.path.clone(),
            snapshot: active.file.snapshot.clone(),
        })
    }

    fn update_stamp_is_current(&self, stamp: Option<&UpdateStamp>) -> bool {
        stamp.is_some_and(|stamp| {
            self.network_document.epoch == stamp.epoch
                && self.network_document.authored_revision() == stamp.revision
                && self.online_networks.active.as_ref().is_some_and(|active| {
                    active.path == stamp.path && Arc::ptr_eq(&active.file.snapshot, &stamp.snapshot)
                })
        })
    }

    fn review_update_source(&self, ctx: &Context, dialog: &mut UpdateDialog, from_table: bool) {
        let Some(stamp) = self.current_update_stamp() else {
            return;
        };
        let mut current = self.mesh.analysis_source_snapshot();
        current.next_node_id = current.next_node_id.max(stamp.snapshot.next_node_id);
        let mode = dialog.mode;
        let source_text = from_table.then(|| dialog.source_text.clone());
        dialog.stamp = Some(stamp);
        dialog.spawn(ctx, move || {
            let (mesh, coordinates) = if let Some(text) = source_text {
                (read_coordinates(&text)?, true)
            } else {
                let Some(file) = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose a Local Network or Site Table")
                        .add_filter(
                            "RidgeCast network or site table",
                            &["json", "yaml", "yml", "ridgecast", "csv", "tsv"],
                        )
                        .pick_file(),
                ) else {
                    return Ok(UpdateResult::Cancelled);
                };
                read_source(file.path())?
            };
            make_review(&current, mesh, coordinates, mode).map(UpdateResult::Reviewed)
        });
    }

    fn apply_update_preview(&self, ctx: &Context, dialog: &mut UpdateDialog) {
        if !self.update_stamp_is_current(dialog.stamp.as_ref()) {
            dialog.error = Some("The working file changed after this preview opened. Choose the source again to review it against the current network.".into());
            return;
        }
        let (Some(stamp), Some(review)) = (dialog.stamp.as_ref(), dialog.review.clone()) else {
            return;
        };
        let mut current = self.mesh.analysis_source_snapshot();
        current.config = self.mesh.config.clone();
        let snapshot = stamp.snapshot.clone();
        dialog.spawn(ctx, move || {
            let (mesh, command) = review.apply(current)?;
            let data = SharedData::capture(&mesh.to_state()).map_err(|error| error.to_string())?;
            let request = snapshot
                .diff(
                    &data,
                    super::new_request_id().map_err(|error| error.to_string())?,
                )
                .map_err(|error| error.to_string())?;
            request.prepare().map_err(|error| error.to_string())?;
            Ok(UpdateResult::Applied(Box::new((mesh, command))))
        });
    }

    pub(super) fn show_online_local_update(&mut self, ctx: &Context) {
        let Some(mut dialog) = self.online_networks.local_update.dialog.take() else {
            return;
        };
        if !self.is_online_network()
            || dialog
                .stamp
                .as_ref()
                .is_some_and(|stamp| stamp.epoch != self.network_document.epoch)
        {
            return;
        }
        if let Some(receiver) = &dialog.pending {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(
                    "The preview worker stopped. Choose the source again.".into(),
                )),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                dialog.pending = None;
                match result {
                    Ok(UpdateResult::Cancelled) => {}
                    Ok(UpdateResult::Reviewed(review)) => dialog.review = Some(review),
                    Ok(UpdateResult::Applied(applied)) => {
                        if self.update_stamp_is_current(dialog.stamp.as_ref())
                            && self.local_update_blocker(dialog.mode).is_none()
                        {
                            let (mesh, command) = *applied;
                            self.mesh = mesh;
                            self.forget_missing_nodes();
                            self.push_command(command);
                            self.save_network();
                            self.trigger_recalculation(ctx, None);
                            self.trigger_coverage_for_selection(ctx, false);
                            self.request_online_save(ctx);
                            return;
                        }
                        dialog.error = Some("The network changed while the preview was being validated. Choose the source again. Your working file was kept.".into());
                    }
                    Err(error) => dialog.error = Some(error),
                }
            }
        }

        let busy = dialog.pending.is_some();
        let action = Cell::new(None);
        let selectable_review = Cell::new(false);
        let showing_review = dialog.review.is_some();
        let blocker = if busy {
            Some("Wait for RidgeCast to finish preparing the preview.")
        } else {
            self.local_update_blocker(dialog.mode)
        };
        let modal = egui::Modal::new(egui::Id::new("online_local_update")).show(ctx, |ui| {
            ui.set_width(475.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
            crate::app::ui::window_layout::scrolling_body_with_footer(ui, |ui| {
                ui.heading(dialog.mode.title());
                if let Some(error) = &dialog.error {
                    ui.label(error);
                }
                if let Some(review) = &mut dialog.review {
                    review_ui(ui, review, dialog.mode, busy);
                    selectable_review.set(review.rows.iter().any(|row| row.selected));
                } else {
                    ui.label("Choose a RidgeCast JSON or YAML project, or use a CSV or tab-separated table with Name, Latitude, and Longitude columns.");
                    if update_button(ui, "Choose Local File…", "Open a file and preview site changes before applying them.", blocker) {
                        action.set(Some(UpdateAction::Browse));
                    }
                    ui.add_enabled(!busy, egui::TextEdit::multiline(&mut dialog.source_text)
                        .desired_width(ui.available_width()).desired_rows(4)
                        .hint_text("Name,Latitude,Longitude").char_limit(MAX_PASTED_TABLE_BYTES))
                        .on_hover_text("Paste a comma- or tab-separated site table with coordinates in decimal degrees. Extra columns can be shared as custom fields after review.")
                        .on_disabled_hover_text("Wait for the current preview to finish.");
                    let blocker = blocker.or_else(|| {
                        if dialog.source_text.len() >= MAX_PASTED_TABLE_BYTES {
                            Some("Choose a local file for a table of this size.")
                        } else {
                            dialog.source_text.trim().is_empty().then_some("Paste a table with at least one site.")
                        }
                    });
                    if update_button(ui, "Preview Pasted Table", "Review the pasted site changes and choose which to apply.", blocker) {
                        action.set(Some(UpdateAction::FromTable));
                    }
                }
            }, |ui| {
                if busy {
                    ui.spinner();
                    ui.label("Preparing site changes…");
                }
                ui.horizontal_wrapped(|ui| {
                    if showing_review {
                        let reason = blocker.or((!selectable_review.get()).then_some("Select at least one site change."));
                        if super::ui::primary_button(
                            ui,
                            reason.is_none(),
                            "Apply Selected Changes",
                            "Apply the selected changes to the working file. RidgeCast checks the host versions when uploading.",
                            reason.unwrap_or_default(),
                        ) {
                            action.set(Some(UpdateAction::Apply));
                        }
                        if update_button(
                            ui,
                            "Choose Another Source",
                            "Return to source selection and discard this preview.",
                            busy.then_some("Wait while RidgeCast validates the selected changes."),
                        ) {
                            action.set(Some(UpdateAction::Back));
                        }
                    }
                    if update_button(ui, "Close", "Close the preview and keep the working file as it is.", None) {
                        action.set(Some(UpdateAction::Close));
                    }
                });
            })
        });
        match action
            .into_inner()
            .or_else(|| modal.should_close().then_some(UpdateAction::Close))
        {
            Some(UpdateAction::Close) => return,
            Some(UpdateAction::Browse) => self.review_update_source(ctx, &mut dialog, false),
            Some(UpdateAction::FromTable) => self.review_update_source(ctx, &mut dialog, true),
            Some(UpdateAction::Apply) => self.apply_update_preview(ctx, &mut dialog),
            Some(UpdateAction::Back) => {
                dialog.review = None;
                dialog.stamp = None;
                dialog.error = None;
            }
            None => {}
        }
        self.online_networks.local_update.dialog = Some(dialog);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(id: u32, name: &str, lat: f64) -> NodeProfile {
        NodeProfile {
            id,
            name: name.into(),
            lat,
            ..Default::default()
        }
    }

    #[test]
    fn local_update_inventory_bindings_stay_private() {
        let mut source = MeshNetwork::new();
        let mut north = site(27, "North", 17.5);
        north.external_key = Some(crate::graph::inventory::ExternalKey {
            source: "PRIVATE-SOURCE".into(),
            value: "PRIVATE-ID".into(),
        });
        source.add_node(north);
        let data = SharedData::capture_for_publication(&source.to_state()).unwrap();
        assert!(data.nodes[0].external_key.is_none());
        assert!(!serde_json::to_string(&data).unwrap().contains("PRIVATE-"));
        let review = make_review(&MeshNetwork::new(), source, false, Mode::Import).unwrap();
        assert!(
            review.rows[0]
                .fields
                .iter()
                .all(|f| !f.after.contains("PRIVATE-"))
        );
        let (mesh, _) = review.apply(MeshNetwork::new()).unwrap();
        assert!(mesh.nodes().next().unwrap().external_key.is_none());
    }

    #[test]
    fn update_keeps_host_ids_and_local_settings_and_previews_deletions_unchecked() {
        let mut current = MeshNetwork::new();
        let mut north = site(5, "North", 47.5);
        north.coverage_range_m = Some(2500.0);
        north.attributes.insert("Private".into(), "Existing".into());
        current.add_node(north);
        current.add_node(site(7, "South", 47.6));
        current.next_node_id = 8;
        let mut source = MeshNetwork::new();
        let mut north = site(2, "North", 47.7);
        north.attributes.insert("Private".into(), "Incoming".into());
        source.add_node(north);
        source.add_node(site(3, "East", 47.8));

        let mut review = make_review(&current, source, false, Mode::Update).unwrap();
        let update = review
            .rows
            .iter_mut()
            .find(|row| matches!(row.change, SiteChange::Update(_)))
            .unwrap();
        assert!(!update.selected);
        assert!(update.fields.iter().any(|field| field.name == "Latitude"));
        update.selected = true;
        let (mesh, _) = review.apply(current).unwrap();
        assert_eq!(mesh.get_node(5).unwrap().lat, 47.7);
        assert_eq!(mesh.get_node(5).unwrap().coverage_range_m, Some(2500.0));
        assert_eq!(mesh.get_node(5).unwrap().attributes["Private"], "Existing");
        assert_eq!(mesh.get_node(8).unwrap().name, "East");
        assert!(mesh.get_node(7).is_some());
    }

    #[test]
    fn coordinate_import_leaves_existing_radios_and_duplicate_names_alone() {
        let mut current = MeshNetwork::new();
        let mut east = site(9, "East", 47.6);
        east.tx_power_dbm = Some(27.0);
        current.add_node(east);
        current.add_node(site(10, "Multiple", 47.7));
        current.add_node(site(11, "Multiple", 47.8));
        current.next_node_id = 12;
        let source = read_coordinates(
            "Name,Latitude,Longitude\nEast,47.5,-122\nMultiple,48,-122\nNew site,47.9,-122\n",
        )
        .unwrap();
        let mut review = make_review(&current, source, true, Mode::Update).unwrap();
        assert_eq!(review.skipped.len(), 1);
        review
            .rows
            .iter_mut()
            .find(|row| matches!(row.change, SiteChange::Update(_)))
            .unwrap()
            .selected = true;
        let (mesh, _) = review.apply(current).unwrap();
        assert_eq!(mesh.get_node(9).unwrap().tx_power_dbm, Some(27.0));
        assert_eq!(mesh.get_node(9).unwrap().lat, 47.5);
        assert_eq!(mesh.get_node(10).unwrap().lat, 47.7);
        assert_eq!(mesh.get_node(12).unwrap().name, "New site");
    }

    #[test]
    fn unchanged_coordinates_still_disclose_radio_changes_before_selection() {
        let mut current = MeshNetwork::new();
        let mut node = site(1, "Hill", 47.5);
        node.tx_power_dbm = Some(12.0);
        current.add_node(node.clone());
        let mut source = MeshNetwork::new();
        node.tx_power_dbm = Some(17.0);
        source.add_node(node);
        let review = make_review(&current, source, false, Mode::Update).unwrap();
        assert_eq!(review.rows.len(), 1);
        assert!(!review.rows[0].selected);
        let field = &review.rows[0].fields[0];
        assert_eq!(field.name, "Transmit power (dBm)");
        assert_eq!(field.before, "12.0");
        assert_eq!(field.after, "17.0");
    }
}
