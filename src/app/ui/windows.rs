//! Secondary application windows and editors.
//!
//! Long-running operations initiated here report through application-owned
//! channels rather than blocking egui's frame loop.

use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};

mod download_row;
pub(crate) mod node_attributes;
mod node_groups;

pub(crate) use node_groups::EditorState as NodeGroupEditorState;

use super::window_layout;
use crate::app::{NetworkCommand, NodeSource, NodeSourceType, RidgeCastApp};
use crate::engine::geodata_sources::{MirrorEndpoint, PopulationSource, PopulationSourceLayout};
use crate::engine::source_probe::{ProbeSource, TerrainProbeKind};
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};

// Test-only: the link-profile plot helpers exercised by the tests at the bottom of this file.
#[cfg(test)]
use super::link_profile::plot::*;

/// How many node names the network-import report lists individually before it
/// summarizes the rest.
const MERGE_REPORTED_NAMES: usize = 20;

type AzimuthTargets = Vec<(crate::graph::models::NodeId, String)>;

#[derive(Clone)]
struct ClipboardPasteRequest {
    epoch: u64,
    session: u64,
    before: NodeProfile,
}

impl ClipboardPasteRequest {
    fn accepts(
        &self,
        epoch: u64,
        session: u64,
        editing: Option<&(crate::graph::models::NodeId, NodeProfile, NodeProfile)>,
        live: Option<&NodeProfile>,
    ) -> bool {
        self.epoch == epoch
            && self.session == session
            && editing.is_some_and(|(id, node, _)| *id == self.before.id && *node == self.before)
            && live.is_some_and(|node| *node == self.before)
    }
}

type ClipboardResult<T> = std::sync::mpsc::Receiver<Result<T, String>>;
type ClipboardPasteReply = (ClipboardPasteRequest, Result<(f64, f64), String>);
type AddNodeCoordinates = (String, String);

/// At most one copy and one coordinate read. Workers only send replies; UI
/// polling never waits on a clipboard lock or a thread.
#[derive(Default)]
pub(crate) struct ClipboardTasks {
    copy: Option<ClipboardResult<()>>,
    paste: Option<(ClipboardPasteRequest, ClipboardResult<(f64, f64)>)>,
    add_node_paste: Option<(AddNodeCoordinates, ClipboardResult<(f64, f64)>)>,
    editor: Option<(u64, crate::graph::models::NodeId)>,
    session: u64,
}

fn clipboard_worker<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> ClipboardResult<T> {
    let ctx = ctx.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        ctx.request_repaint();
    });
    rx
}

impl ClipboardTasks {
    pub(crate) fn add_node_paste_pending(&self) -> bool {
        self.add_node_paste.is_some()
    }

    pub(crate) fn start_add_node_paste(
        &mut self,
        coordinates: AddNodeCoordinates,
        ctx: &egui::Context,
    ) {
        if self.add_node_paste.is_none() {
            self.add_node_paste = Some((
                coordinates,
                clipboard_worker(ctx, super::coordinates_from_clipboard),
            ));
        }
    }

    pub(crate) fn cancel_add_node_paste(&mut self) {
        self.add_node_paste = None;
    }

    pub(crate) fn poll_add_node_paste(
        &mut self,
        latitude: &str,
        longitude: &str,
    ) -> Option<Result<(f64, f64), String>> {
        let ((old_latitude, old_longitude), receiver) = self.add_node_paste.as_ref()?;
        let reply = match receiver.try_recv() {
            Ok(reply) => reply,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        let accepts = old_latitude == latitude && old_longitude == longitude;
        self.add_node_paste = None;
        accepts.then_some(reply)
    }

    fn sync_editor(&mut self, epoch: u64, id: Option<crate::graph::models::NodeId>) {
        let editor = id.map(|id| (epoch, id));
        if self.editor != editor {
            self.editor = editor;
            self.session = self.session.wrapping_add(1);
            self.paste = None;
        }
    }

    fn copy(&mut self, text: String, ctx: &egui::Context) {
        if self.copy.is_some() {
            return;
        }
        self.copy = Some(clipboard_worker(ctx, move || {
            let mut clipboard = arboard::Clipboard::new()
                .map_err(|_| "Could not access system clipboard.".to_owned())?;
            clipboard
                .set_text(text)
                .map_err(|error| format!("Could not copy to clipboard: {error}"))
        }));
    }

    fn paste(&mut self, request: ClipboardPasteRequest, ctx: &egui::Context) {
        if self.paste.is_none() {
            self.paste = Some((
                request,
                clipboard_worker(ctx, super::coordinates_from_clipboard),
            ));
        }
    }

    fn poll_copy(&mut self) -> Option<Result<(), String>> {
        let result = match self.copy.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        self.copy = None;
        Some(result)
    }

    fn poll_paste(&mut self) -> Option<ClipboardPasteReply> {
        let result = match self.paste.as_ref()?.1.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        let (request, _) = self.paste.take()?;
        Some((request, result))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AzimuthTargetKey {
    identity: crate::graph::routing::NodeListIdentity,
    epoch: u64,
    document_revision: u64,
    topology_revision: u64,
    exclude: Option<crate::graph::models::NodeId>,
}

#[derive(Default)]
struct AzimuthTargetSlot {
    key: Option<AzimuthTargetKey>,
    generation: u64,
    worker: crate::app::background_cache::LatestCache<u64, AzimuthTargets>,
}

/// Independent slots let both editors stay open without canceling each
/// other's different self-exclusion requests.
#[derive(Default)]
pub(crate) struct AzimuthTargetCache {
    node: AzimuthTargetSlot,
    systems: AzimuthTargetSlot,
}

impl AzimuthTargetCache {
    fn frame(
        &mut self,
        mesh: &crate::graph::routing::MeshNetwork,
        document: &crate::app::network_document::NetworkDocumentState,
        exclude: Option<crate::graph::models::NodeId>,
        ctx: &egui::Context,
    ) -> Option<std::sync::Arc<AzimuthTargets>> {
        let slot = if exclude.is_some() {
            &mut self.node
        } else {
            &mut self.systems
        };
        let key = AzimuthTargetKey {
            identity: mesh.node_list_identity(),
            epoch: document.epoch,
            document_revision: document.revision,
            topology_revision: mesh.topology_revision(),
            exclude,
        };
        if slot.key.as_ref() != Some(&key) {
            slot.key = Some(key);
            slot.generation = slot.generation.wrapping_add(1);
        }
        slot.worker.update_with(Some(slot.generation), |_, cancel| {
            let source = mesh.node_list_source();
            let ctx = ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mesh = source.into_mesh();
                let mut choices = Vec::new();
                for node in mesh.nodes() {
                    if cancel.is_canceled() {
                        ctx.request_repaint();
                        return;
                    }
                    if Some(node.id) != exclude {
                        let label = node.active_name().to_owned();
                        choices.push((label.to_lowercase(), node.id, label));
                    }
                }
                drop(mesh);
                choices.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                if !cancel.is_canceled() {
                    let result = choices
                        .into_iter()
                        .map(|(_, id, label)| (id, label))
                        .collect();
                    let _ = tx.send(Some(result));
                }
                ctx.request_repaint();
            });
            rx
        })
    }
}

pub(crate) const TILT_TOOLTIP: &str = "\
Where the main lobe points in elevation: positive tilts the beam above the \
horizon, negative below it.
The link profile window shows the resulting beam against each path, but tilt is \
charged against RF gain only when an optional vertical taper or measured elevation cut is enabled.";

pub(crate) const DIRECTIONAL_TOOLTIP: &str = "\
Omnidirectional antennas radiate their full gain at every bearing.
A directional antenna reaches its rated gain only along its azimuth and \
falls off toward the back by the front-to-back ratio.";

pub(crate) const AZIMUTH_TOOLTIP: &str = "\
Compass heading the main lobe points, in degrees true: 0 = North, 90 = East, \
180 = South, 270 = West.
Use \"Select target…\" to lock the antenna onto another unit; the heading is \
then recomputed whenever either unit moves, and this box is read-only until \
the lock is cleared.";

pub(crate) const FRONT_TO_BACK_TOOLTIP: &str = "\
How much weaker the antenna is directly behind the boresight than in front of \
it. Larger values mean a more sharply focused antenna.
Rules of thumb: 0 dB behaves like an omni, 10-15 dB for a corner reflector or \
panel, ~20 dB for a typical Yagi, 30 dB or more for a dish.
Gain is tapered smoothly between the front and the back, so a signal off the \
side of the antenna loses half of this value.";

/// A filesystem-safe stand-in for a node source's host, used to make its cache
/// file recognizable to a human browsing the cache directory.
///
/// The host is only a label -- the hash beside it is what makes the name unique
/// -- so anything outside a conservative allowlist is folded to `_` rather than
/// preserved. A node source URL is user-supplied and can be shared in a
/// `node_sources.json`, and the previous version split the authority off the
/// URL and dropped it into the path after replacing only `:`. That let a URL
/// whose authority contained `..` and a separator walk the cache write out of
/// the cache directory -- on Windows, where `\` is also a separator, something
/// as ordinary-looking as `http://..\..\evil/` was enough.
pub(crate) fn cache_name_fragment(url: &str) -> String {
    let host = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    let sanitized: String = host
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '.' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    // `..` survives the character filter, and a name that is nothing but dots
    // is a directory reference rather than a file.
    if sanitized.is_empty() || sanitized.chars().all(|character| character == '.') {
        return "unknown".to_string();
    }
    sanitized
}

/// Draw arrows directly so their appearance does not depend on font coverage.
fn ordering_button(ui: &mut egui::Ui, enabled: bool, up: bool, label: &str) -> egui::Response {
    let response = ui.add_enabled(
        enabled,
        egui::Button::new("").min_size(egui::vec2(20.0, 20.0)),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if ui.is_rect_visible(response.rect) {
        let center = response.rect.center();
        let direction = if up { -1.0 } else { 1.0 };
        let tip = center + egui::vec2(0.0, direction * 5.0);
        let stroke = ui.style().interact(&response).fg_stroke;
        ui.painter()
            .line_segment([center - egui::vec2(0.0, direction * 5.0), tip], stroke);
        ui.painter().add(egui::Shape::line(
            vec![
                tip + egui::vec2(-4.0, -direction * 4.0),
                tip,
                tip + egui::vec2(4.0, -direction * 4.0),
            ],
            stroke,
        ));
    }
    response.on_hover_text(label)
}

/// Editable failover list of terrain mirror endpoints, tried top to bottom.
/// Reorders and removals are applied after the loop so indices stay valid mid-draw.
/// Returns true when the list or any endpoint changed.
fn ordered_mirror_endpoint_list(
    ui: &mut egui::Ui,
    id: &str,
    endpoints: &mut Vec<MirrorEndpoint>,
    schema: &str,
    tests: &mut crate::app::source_tests::SourceTests,
    kind: TerrainProbeKind,
) -> bool {
    ui.small(schema);
    let mut changed = false;
    let mut move_item = None;
    let mut remove_item = None;

    for index in 0..endpoints.len() {
        ui.push_id((id, index), |ui| {
            ui.horizontal(|ui| {
                if ordering_button(ui, index > 0, true, "Try this mirror earlier").clicked() {
                    move_item = Some((index, index - 1));
                }
                if ordering_button(
                    ui,
                    index + 1 < endpoints.len(),
                    false,
                    "Try this mirror later",
                )
                .clicked()
                {
                    move_item = Some((index, index + 1));
                }
                if ui
                    .add(egui::Button::new("×").min_size(egui::vec2(20.0, 20.0)))
                    .on_hover_text("Remove this endpoint from the preference list")
                    .clicked()
                {
                    remove_item = Some(index);
                }
                ui.label(format!("{}.", index + 1));
                let endpoint = &mut endpoints[index];
                tests.button(ui, ProbeSource::Terrain(endpoint.clone(), kind));
                if ui
                    .checkbox(&mut endpoint.enabled, "")
                    .on_hover_text("Include this endpoint in the failover order")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut endpoint.label).desired_width(150.0))
                    .on_hover_text("Short name shown for this mirror")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut endpoint.url_template).desired_width(430.0),
                    )
                    .on_hover_text("Endpoint URL template. Keep the required placeholders intact.")
                    .changed()
                {
                    changed = true;
                }
            });
            tests.status(ui, &ProbeSource::Terrain(endpoints[index].clone(), kind));
        });
    }

    if let Some((from, to)) = move_item {
        endpoints.swap(from, to);
        changed = true;
    }
    if let Some(index) = remove_item {
        endpoints.remove(index);
        changed = true;
    }
    if ui
        .button("Add endpoint")
        .on_hover_text("Add another same-format mirror to this list")
        .clicked()
    {
        endpoints.push(MirrorEndpoint::default());
        changed = true;
    }

    changed
}

/// Editable failover list of population (WorldPop) sources; same contract as
/// `ordered_mirror_endpoint_list`. Returns true when anything changed.
fn ordered_population_source_list(
    ui: &mut egui::Ui,
    sources: &mut Vec<PopulationSource>,
    tests: &mut crate::app::source_tests::SourceTests,
) -> bool {
    ui.small(
        "RidgeCast tries enabled sources from top to bottom. Cached UN-adjusted constrained country rasters are not re-downloaded.",
    );
    let mut changed = false;
    let mut move_item = None;
    let mut remove_item = None;

    for index in 0..sources.len() {
        ui.push_id(("population_source", index), |ui| {
            ui.horizontal(|ui| {
                if ordering_button(ui, index > 0, true, "Try this source earlier").clicked()
                {
                    move_item = Some((index, index - 1));
                }
                if ordering_button(ui, index + 1 < sources.len(), false, "Try this source later").clicked()
                {
                    move_item = Some((index, index + 1));
                }
                if ui
                    .add(egui::Button::new("×").min_size(egui::vec2(20.0, 20.0)))
                    .on_hover_text("Remove this population source from the preference list")
                    .clicked()
                {
                    remove_item = Some(index);
                }
                ui.label(format!("{}.", index + 1));
                let source = &mut sources[index];
                tests.button(ui, ProbeSource::Population(source.clone()));
                if ui
                    .checkbox(&mut source.enabled, "")
                    .on_hover_text("Include this population source in the failover order")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut source.label).desired_width(150.0))
                    .on_hover_text("Short name shown for this population source")
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(egui::TextEdit::singleline(&mut source.base_url).desired_width(330.0))
                    .on_hover_text("Base URL for this population source")
                    .changed()
                {
                    changed = true;
                }
                let previous_layout = source.layout;
                let layout_response = egui::ComboBox::from_id_salt("population_layout")
                    .selected_text(source.layout.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::FlatTiff,
                            PopulationSourceLayout::FlatTiff.label(),
                        )
                        .on_hover_text("Requests {base}/{iso3}_ppp_2020_UNadj_constrained.tif.");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::WorldPopDirectory,
                            PopulationSourceLayout::WorldPopDirectory.label(),
                        )
                        .on_hover_text("Requests {base}/{ISO3}/{iso3}_ppp_2020_UNadj_constrained.tif.");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::SourceCooperativeDirectory,
                            PopulationSourceLayout::SourceCooperativeDirectory.label(),
                        )
                        .on_hover_text("Requests {base}/{iso3}/{iso3}_ppp_2020_UNadj_constrained.tif (lowercase country directory).");
                        ui.selectable_value(
                            &mut source.layout,
                            PopulationSourceLayout::GitHubRelease,
                            PopulationSourceLayout::GitHubRelease.label(),
                        )
                        .on_hover_text("Uses GitHub Release assets below the configured base URL.");
                    });
                layout_response
                    .response
                    .on_hover_text("Choose the path schema supplied by this source.");
                if source.layout != previous_layout {
                    // Multipart 7z only exists for GitHub Release assets.
                    if source.layout != PopulationSourceLayout::GitHubRelease {
                        source.multipart_7z = false;
                    }
                    changed = true;
                }
                if ui
                    .add_enabled(
                        source.layout == PopulationSourceLayout::GitHubRelease,
                        egui::Checkbox::new(&mut source.multipart_7z, "7z parts"),
                    )
                    .on_hover_text(
                        "For GitHub Release sources, download .7z.001, .7z.002, and later parts, reassemble them, then extract the expected TIFF. Disabled requests a raw TIFF asset instead.",
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            tests.status(ui, &ProbeSource::Population(sources[index].clone()));
        });
    }

    if let Some((from, to)) = move_item {
        sources.swap(from, to);
        changed = true;
    }
    if let Some(index) = remove_item {
        sources.remove(index);
        changed = true;
    }
    if ui
        .button("Add population source")
        .on_hover_text("Add another population source to this list")
        .clicked()
    {
        sources.push(PopulationSource::default());
        changed = true;
    }

    changed
}

/// Draws the azimuth and front-to-back rows shared by the Systems Manager and
/// the node editor.
///
/// `targets` is the `(id, label)` list offered by the "Select target…" button.
/// `live_bearing_deg` is the bearing the lock currently resolves to; pass
/// `None` where there is no single answer (a system is shared by many nodes, so
/// its lock resolves differently for each one).
///
/// Returns true when the user changed something.
fn directional_antenna_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    azimuth_deg: &mut f64,
    target_id: &mut Option<crate::graph::models::NodeId>,
    front_to_back_db: &mut f64,
    targets: Option<&[(crate::graph::models::NodeId, String)]>,
    live_bearing_deg: Option<f64>,
) -> bool {
    let mut changed = false;
    let locked = target_id.is_some();

    if locked && let Some(bearing) = live_bearing_deg {
        // Keep the stored azimuth in step with the target so anything reading
        // the raw profile sees the same heading the lock is enforcing.
        if (*azimuth_deg - bearing).abs() > 1e-6 {
            *azimuth_deg = bearing;
            changed = true;
        }
    }

    ui.horizontal(|ui| {
        ui.label("Azimuth:").on_hover_text(AZIMUTH_TOOLTIP);
        let azimuth_response = ui.add_enabled(
            !locked,
            crate::app::ui::drag_value(azimuth_deg)
                .speed(1.0)
                .range(0.0..=360.0)
                .suffix("°"),
        );
        if azimuth_response.changed() {
            changed = true;
        }
        azimuth_response.on_hover_text(AZIMUTH_TOOLTIP);

        let button_label = match *target_id {
            Some(id) => {
                let label = targets
                    .unwrap_or_default()
                    .iter()
                    .find(|(target, _)| *target == id)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| id.to_string());
                format!("🔒 {}", label)
            }
            None => "Select target…".to_string(),
        };
        let button_hover = if locked {
            "Locked onto this unit. Pick a different one to re-aim the antenna."
        } else {
            "Keep this antenna aimed at another unit as either one moves."
        };

        ui.menu_button(button_label, |ui| {
            let Some(targets) = targets else {
                ui.spinner();
                ui.weak("Preparing target sites…");
                return;
            };
            let filter_id = egui::Id::new((id_salt, "azimuth_target_filter"));
            let mut filter: String = ui.data(|d| d.get_temp(filter_id).unwrap_or_default());
            if ui
                .add(
                    egui::TextEdit::singleline(&mut filter)
                        .hint_text("Filter…")
                        .desired_width(180.0),
                )
                .changed()
            {
                ui.data_mut(|d| d.insert_temp(filter_id, filter.clone()));
            }

            let needle = filter.to_lowercase();
            let mut any_shown = false;
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for (id, label) in targets {
                        if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                            continue;
                        }
                        any_shown = true;
                        let selected = *target_id == Some(*id);
                        if ui.selectable_label(selected, label).clicked() {
                            *target_id = Some(*id);
                            changed = true;
                            ui.close();
                        }
                    }
                });
            if !any_shown {
                ui.weak(if targets.is_empty() {
                    "No other units to aim at."
                } else {
                    "No units match the filter."
                });
            }
        })
        .response
        .on_hover_text(button_hover);

        if locked
            && ui
                .button("❌")
                .on_hover_text("Clear the lock and set the azimuth by hand.")
                .clicked()
        {
            *target_id = None;
            changed = true;
        }
    });

    if locked && live_bearing_deg.is_none() {
        ui.weak("Azimuth is computed separately for each node using this system.");
    }

    ui.horizontal(|ui| {
        ui.label("Front-to-back:")
            .on_hover_text(FRONT_TO_BACK_TOOLTIP);
        if ui
            .add(
                crate::app::ui::drag_value(front_to_back_db)
                    .speed(0.5)
                    .range(0.0..=60.0)
                    .suffix(" dB"),
            )
            .on_hover_text(FRONT_TO_BACK_TOOLTIP)
            .changed()
        {
            changed = true;
        }
    });

    changed
}

/// A plain (non-optional) field in the bulk editor.
///
/// `apply` is the "leave unchanged" switch: while it is false the field is
/// never written to any node, regardless of what the widget beside it reads.
/// `mixed` records that the selected nodes did not agree on a starting value,
/// so the editor can say so instead of pretending one of them is the truth.
#[derive(Clone)]
pub struct BulkField<T> {
    pub apply: bool,
    pub mixed: bool,
    pub value: T,
}

impl<T: PartialEq + Clone> BulkField<T> {
    /// Seeds the field from the selection: the shared value when every node
    /// agrees, otherwise `fallback` flagged as mixed.
    fn from_selection<'a, I: Iterator<Item = &'a T>>(mut values: I, fallback: T) -> Self
    where
        T: 'a,
    {
        let first = match values.next() {
            Some(first) => first.clone(),
            None => {
                return Self {
                    apply: false,
                    mixed: false,
                    value: fallback,
                };
            }
        };
        let mixed = values.any(|value| *value != first);
        Self {
            apply: false,
            mixed,
            value: if mixed { fallback } else { first },
        }
    }
}

/// An `Option<f64>` override field in the bulk editor.
///
/// Three states rather than two: not applied at all (leave every node alone),
/// applied with `override_on` clear (write `None`, i.e. inherit the system),
/// or applied with `override_on` set (write `Some(value)`). `value` keeps its
/// number while the override is off so toggling it back does not lose it.
#[derive(Clone)]
pub struct BulkOverride {
    pub apply: bool,
    pub mixed: bool,
    pub override_on: bool,
    pub value: f64,
}

impl BulkOverride {
    /// Seeds from the selection. `fallback` is the number shown when the nodes
    /// disagree or when none of them has the override set. The override starts on only
    /// when every node agrees and has one.
    fn from_selection<'a, I: Iterator<Item = &'a Option<f64>>>(values: I, fallback: f64) -> Self {
        let values: Vec<Option<f64>> = values.copied().collect();
        let first = values.first().copied().flatten();
        let mixed = values.windows(2).any(|pair| pair[0] != pair[1]);
        Self {
            apply: false,
            mixed,
            override_on: !mixed && first.is_some(),
            value: if mixed {
                fallback
            } else {
                first.unwrap_or(fallback)
            },
        }
    }

    /// The value this field would write, or `None` when it is left unchanged.
    fn resolved(&self) -> Option<Option<f64>> {
        self.apply.then_some({
            if self.override_on {
                Some(self.value)
            } else {
                None
            }
        })
    }
}

/// How the bulk node editor updates group memberships across selected nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkGroupMode {
    AddToGroups,
    RemoveFromGroups,
    ReplaceGroups,
}

impl BulkGroupMode {
    pub const ALL: [Self; 3] = [
        Self::AddToGroups,
        Self::RemoveFromGroups,
        Self::ReplaceGroups,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AddToGroups => "Add to selected groups",
            Self::RemoveFromGroups => "Remove from selected groups",
            Self::ReplaceGroups => "Replace groups with selected",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::AddToGroups => "Keep each node's existing groups and add the ticked groups.",
            Self::RemoveFromGroups => {
                "Remove the ticked groups while leaving all other groups untouched."
            }
            Self::ReplaceGroups => {
                "Clear each node's existing groups and set them to only the ticked groups."
            }
        }
    }
}

/// Working state for the multi-node editor.
///
/// Only fields shared by every node are offered; per-node identity (id, name,
/// shortname, latitude, longitude) is deliberately absent because there is no
/// sensible single value to broadcast.
#[derive(Clone)]
pub struct BulkNodeEdit {
    /// Nodes the batch will be applied to, in the order they were selected.
    pub ids: Vec<crate::graph::models::NodeId>,
    pub node_type: BulkField<crate::graph::models::NodeType>,
    pub enabled: BulkField<bool>,
    pub hidden: BulkField<bool>,
    pub system_id: BulkField<String>,
    pub tx_power_dbm: BulkOverride,
    pub rx_sensitivity_dbm: BulkOverride,
    pub antenna_gain_dbi: BulkOverride,
    pub antenna_height_agl: BulkOverride,
    /// `None` means "inherit the system's reference", matching the single-node
    /// editor. Gated by its own `apply` flag like every other field.
    pub antenna_height_reference: BulkField<Option<crate::graph::models::HeightReference>>,
    pub system_loss_db: BulkOverride,
    /// `None` here means "inherit the system's pattern"; the field is still
    /// gated by its own `apply` flag like every other one.
    pub antenna_directional: BulkField<Option<bool>>,
    pub antenna_azimuth_deg: BulkOverride,
    pub antenna_front_to_back_db: BulkOverride,
    pub antenna_elevation_deg: BulkField<f64>,
    /// Stored in kilometers to match the single-node editor's slider.
    pub coverage_range_km: BulkOverride,
    pub coverage_resolution_m: BulkField<f64>,
    pub coverage_angular_resolution_deg: BulkField<f64>,
    /// Range circle configuration.  `None` means "no circles", matching the
    /// single-node editor's toggle.
    pub range_circles: BulkField<Option<crate::graph::models::RangeCirclesConfig>>,
    pub groups_apply: bool,
    pub groups_mode: BulkGroupMode,
    pub groups_selected: Vec<String>,
    pub groups_mixed: bool,
    group_filter: String,
    pub new_group_name: String,
}

/// Placeholder shown in place of a value the selected nodes disagree on.
pub(crate) const MIXED_VALUE_HINT: &str = "(mixed)";

impl BulkNodeEdit {
    /// Builds an editor for `nodes` with every field starting out unchanged.
    /// `default_range_km` is the app-wide coverage range, used as the shown
    /// number for nodes that carry no range override of their own.
    pub fn new(nodes: &[NodeProfile], default_range_km: f64) -> Self {
        let ranges_km: Vec<Option<f64>> = nodes
            .iter()
            .map(|node| node.coverage_range_m.map(|m| m / 1000.0))
            .collect();
        let system_ids: Vec<String> = nodes
            .iter()
            .map(|node| {
                node.system_id
                    .clone()
                    .unwrap_or_else(|| "Default System".to_string())
            })
            .collect();

        Self {
            ids: nodes.iter().map(|node| node.id).collect(),
            node_type: BulkField::from_selection(
                nodes.iter().map(|node| &node.node_type),
                crate::graph::models::NodeType::Repeater,
            ),
            enabled: BulkField::from_selection(nodes.iter().map(|node| &node.enabled), true),
            hidden: BulkField::from_selection(nodes.iter().map(|node| &node.hidden), false),
            system_id: BulkField::from_selection(system_ids.iter(), "Default System".to_string()),
            tx_power_dbm: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.tx_power_dbm),
                20.0,
            ),
            rx_sensitivity_dbm: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.rx_sensitivity_dbm),
                -90.0,
            ),
            antenna_gain_dbi: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.antenna_gain_dbi),
                5.0,
            ),
            antenna_height_agl: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.antenna_height_agl),
                6.0,
            ),
            antenna_height_reference: BulkField::from_selection(
                nodes.iter().map(|node| &node.antenna_height_reference),
                None,
            ),
            system_loss_db: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.system_loss_db),
                0.0,
            ),
            antenna_directional: BulkField::from_selection(
                nodes.iter().map(|node| &node.antenna_directional),
                None,
            ),
            antenna_azimuth_deg: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.antenna_azimuth_deg),
                0.0,
            ),
            antenna_front_to_back_db: BulkOverride::from_selection(
                nodes.iter().map(|node| &node.antenna_front_to_back_db),
                crate::graph::models::DEFAULT_FRONT_TO_BACK_DB,
            ),
            antenna_elevation_deg: BulkField::from_selection(
                nodes.iter().map(|node| &node.antenna_elevation_deg),
                0.0,
            ),
            coverage_range_km: BulkOverride::from_selection(ranges_km.iter(), default_range_km),
            coverage_resolution_m: BulkField::from_selection(
                nodes.iter().map(|node| &node.coverage_resolution_m),
                50.0,
            ),
            coverage_angular_resolution_deg: BulkField::from_selection(
                nodes
                    .iter()
                    .map(|node| &node.coverage_angular_resolution_deg),
                1.0,
            ),
            range_circles: BulkField::from_selection(
                nodes.iter().map(|node| &node.range_circles),
                None,
            ),
            groups_apply: false,
            groups_mode: BulkGroupMode::AddToGroups,
            groups_mixed: {
                let first = nodes.first().map(|node| &node.groups);
                first.is_some_and(|first| nodes.iter().any(|node| &node.groups != first))
            },
            groups_selected: {
                let first = nodes.first().map(|node| &node.groups);
                if first.is_some_and(|first| nodes.iter().all(|node| &node.groups == first)) {
                    first.cloned().unwrap_or_default()
                } else {
                    Vec::new()
                }
            },
            group_filter: String::new(),
            new_group_name: String::new(),
        }
    }

    /// Whether the user has armed at least one field. Nothing is written and no
    /// undo entry is pushed while this is false.
    pub fn has_changes(&self) -> bool {
        self.node_type.apply
            || self.enabled.apply
            || self.hidden.apply
            || self.system_id.apply
            || self.tx_power_dbm.apply
            || self.rx_sensitivity_dbm.apply
            || self.antenna_gain_dbi.apply
            || self.antenna_height_agl.apply
            || self.antenna_height_reference.apply
            || self.system_loss_db.apply
            || self.antenna_directional.apply
            || self.antenna_azimuth_deg.apply
            || self.antenna_front_to_back_db.apply
            || self.antenna_elevation_deg.apply
            || self.coverage_range_km.apply
            || self.coverage_resolution_m.apply
            || self.coverage_angular_resolution_deg.apply
            || self.range_circles.apply
            || self.groups_apply
    }

    fn has_advanced_changes(&self) -> bool {
        self.rx_sensitivity_dbm.apply
            || self.antenna_height_reference.apply
            || self.system_loss_db.apply
            || self.antenna_directional.apply
            || self.antenna_azimuth_deg.apply
            || self.antenna_front_to_back_db.apply
            || self.antenna_elevation_deg.apply
            || self.coverage_range_km.apply
            || self.coverage_resolution_m.apply
            || self.coverage_angular_resolution_deg.apply
            || self.range_circles.apply
    }

    /// Writes only the armed fields onto `node`, leaving every other field
    /// (including name, coordinates and id) exactly as it was.
    pub fn apply_to(&self, node: &mut NodeProfile) {
        if self.node_type.apply {
            node.node_type = self.node_type.value.clone();
        }
        if self.enabled.apply {
            node.enabled = self.enabled.value;
        }
        if self.hidden.apply {
            node.hidden = self.hidden.value;
        }
        if self.system_id.apply {
            node.system_id = Some(self.system_id.value.clone());
        }
        if let Some(value) = self.tx_power_dbm.resolved() {
            node.tx_power_dbm = value;
        }
        if let Some(value) = self.rx_sensitivity_dbm.resolved() {
            node.rx_sensitivity_dbm = value;
        }
        if let Some(value) = self.antenna_gain_dbi.resolved() {
            node.antenna_gain_dbi = value;
        }
        if let Some(value) = self.antenna_height_agl.resolved() {
            node.antenna_height_agl = value;
        }
        if self.antenna_height_reference.apply {
            node.antenna_height_reference = self.antenna_height_reference.value;
        }
        if let Some(value) = self.system_loss_db.resolved() {
            node.system_loss_db = value;
        }
        if self.antenna_directional.apply {
            node.antenna_directional = self.antenna_directional.value;
            // An omni (or an inherited pattern) has no boresight of its own, so
            // a stale azimuth lock would keep re-aiming an antenna that no
            // longer points anywhere in particular.
            if self.antenna_directional.value != Some(true) {
                node.antenna_azimuth_target_id = None;
            }
        }
        if let Some(value) = self.antenna_azimuth_deg.resolved() {
            node.antenna_azimuth_deg = value;
        }
        if let Some(value) = self.antenna_front_to_back_db.resolved() {
            node.antenna_front_to_back_db = value;
        }
        if self.antenna_elevation_deg.apply {
            node.antenna_elevation_deg = self.antenna_elevation_deg.value;
        }
        if let Some(value) = self.coverage_range_km.resolved() {
            node.coverage_range_m = value.map(|km| km * 1000.0);
        }
        if self.coverage_resolution_m.apply {
            node.coverage_resolution_m = self.coverage_resolution_m.value;
        }
        if self.coverage_angular_resolution_deg.apply {
            node.coverage_angular_resolution_deg = self.coverage_angular_resolution_deg.value;
        }
        if self.range_circles.apply {
            node.range_circles = self.range_circles.value.clone();
        }
        if self.groups_apply {
            match self.groups_mode {
                BulkGroupMode::AddToGroups => {
                    for gid in &self.groups_selected {
                        node.add_group(gid.clone());
                    }
                }
                BulkGroupMode::RemoveFromGroups => {
                    for gid in &self.groups_selected {
                        node.remove_group(gid);
                    }
                }
                BulkGroupMode::ReplaceGroups => {
                    node.groups.clear();
                    for gid in &self.groups_selected {
                        node.add_group(gid.clone());
                    }
                }
            }
        }
    }
}

/// Display names of groups shared by all existing nodes in `node_ids`, sorted alphabetically.
fn common_group_names(
    mesh: &crate::graph::routing::MeshNetwork,
    node_ids: &[crate::graph::models::NodeId],
) -> Vec<String> {
    let mut iter = node_ids.iter().filter_map(|id| mesh.get_node(*id));
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let mut shared: std::collections::BTreeSet<&str> =
        first.groups.iter().map(String::as_str).collect();
    for node in iter {
        shared.retain(|gid| node.in_group(gid));
        if shared.is_empty() {
            return Vec::new();
        }
    }
    let mut names: Vec<String> = shared
        .into_iter()
        .map(|gid| {
            mesh.get_group(gid)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| gid.to_owned())
        })
        .collect();
    names.sort_by_cached_key(|name| name.to_lowercase());
    names
}

/// Reusable multi-group picker + inline new-group field for import and merge dialogs.
pub(crate) fn show_import_group_picker_ui(
    ui: &mut egui::Ui,
    id_salt: &str,
    mesh: &crate::graph::routing::MeshNetwork,
    target: &mut crate::graph::models::ImportGroupTarget,
    suggested_name: Option<&str>,
) {
    target
        .group_ids
        .retain(|group_id| mesh.groups.contains_key(group_id));
    let available = mesh.available_groups();
    let selected_summary = if target.group_ids.is_empty() {
        "None".to_string()
    } else {
        target
            .group_ids
            .iter()
            .filter_map(|gid| mesh.get_group(gid).map(|g| g.name.clone()))
            .collect::<Vec<_>>()
            .join(", ")
    };

    ui.horizontal_wrapped(|ui| {
        ui.label("Assign Group(s):")
            .on_hover_text("Optional node group(s) to assign to the resulting nodes.");
        if !available.is_empty() {
            ui.push_id((id_salt, "existing_menu"), |ui| {
                ui.menu_button(format!("Existing: {selected_summary}"), |ui| {
                    for group in &available {
                        let mut is_selected = target.group_ids.iter().any(|id| id == &group.id);
                        ui.horizontal(|ui| {
                            if let Some(color) = group.color {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(10.0, 10.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(
                                    rect.center(),
                                    4.0,
                                    egui::Color32::from_rgba_unmultiplied(
                                        color[0], color[1], color[2], color[3],
                                    ),
                                );
                                resp.on_hover_text(format!("Group color for \"{}\".", group.name));
                            }
                            if ui
                                .checkbox(&mut is_selected, &group.name)
                                .on_hover_text(format!("Assign imported nodes to \"{}\".", group.name))
                                .changed()
                            {
                                if is_selected {
                                    if !target.group_ids.contains(&group.id) {
                                        target.group_ids.push(group.id.clone());
                                    }
                                } else {
                                    target.group_ids.retain(|id| id != &group.id);
                                }
                            }
                        });
                    }
                })
                .response
                .on_hover_text("Choose existing node group(s) for the imported nodes.");
            });
        }
        ui.add(
            egui::TextEdit::singleline(&mut target.new_group_name)
                .desired_width(170.0)
                .hint_text("New group (; for multiple)"),
        )
        .on_hover_text("Create and assign new node group(s) on import. Separate multiple group names with ';'.");

        if let Some(stem) = suggested_name.map(str::trim).filter(|s| !s.is_empty())
            && target.new_group_name.trim() != stem
            && ui
                .button("Use File Name")
                .on_hover_text(format!("Create or match a group named \"{stem}\"."))
                .clicked()
        {
            target.new_group_name = stem.to_string();
        }
        if !target.is_empty()
            && ui
                .button("Clear")
                .on_hover_text("Clear the target group assignment.")
                .clicked()
        {
            target.clear();
        }
    });
}

/// A node action picked from a right-click menu.
pub(crate) enum NodeMenuRequest {
    /// Open the single-node editor (one id) or the bulk editor (several).
    Edit(Vec<crate::graph::models::NodeId>),
    /// Copy the named node; the caller decides where the copy lands.
    Duplicate(crate::graph::models::NodeId),
    SetHidden(Vec<crate::graph::models::NodeId>, bool),
    SetEnabled(Vec<crate::graph::models::NodeId>, bool),
    ToggleGroup(Vec<crate::graph::models::NodeId>, String),
    RemoveFromAllGroups(Vec<crate::graph::models::NodeId>),
    OpenGroupsManager,
    Delete(Vec<crate::graph::models::NodeId>),
    /// Pin the independent-paths overlay to these two nodes.
    ShowIndependentPaths(crate::graph::models::NodeId, crate::graph::models::NodeId),
}

/// Label for one node-menu action.
///
/// One node keeps the singular wording the app has always used, naming the node
/// where the old menu did. Several switch to a counted plural ("Delete 7
/// nodes") so the menu says up front how much it is about to change.
pub(crate) fn node_action_label(verb: &str, count: usize, single_name: Option<&str>) -> String {
    if count > 1 {
        format!("{} {} nodes", verb, count)
    } else if let Some(name) = single_name.filter(|name| !name.is_empty()) {
        format!("{} Node {}", verb, name)
    } else {
        format!("{} Node", verb)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NodeMenuAccess {
    pub(crate) edit_nodes: bool,
    pub(crate) edit_catalog: bool,
}

pub(crate) const VIEW_ONLY_NETWORK: &str =
    "This network is read-only. Ask the publisher for an edit link to change nodes.";
pub(crate) const PUBLISHER_ONLY_CATALOG: &str = "Open the shared network as its administrator or publisher to change shared systems and group definitions.";

/// Draws the node section of the context menu and returns the selected action.
/// Uses counted labels such as "Disable 5 nodes" for batches, which cannot be duplicated.
/// A mixed batch can be hidden if any node is visible and disabled if any node is enabled.
pub(crate) fn node_context_menu_items(
    ui: &mut egui::Ui,
    mesh: &crate::graph::routing::MeshNetwork,
    ids: &[crate::graph::models::NodeId],
    access: NodeMenuAccess,
) -> Option<NodeMenuRequest> {
    if ids.is_empty() {
        return None;
    }
    let count = ids.len();
    let multi = count > 1;
    let single_name = mesh
        .get_node(ids[0])
        .map(|node| node.name.clone())
        .unwrap_or_default();
    let any_visible = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| !node.hidden);
    let any_enabled = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| node.enabled);

    let mut request = None;
    if !access.edit_nodes {
        ui.weak("View-only network")
            .on_hover_text(VIEW_ONLY_NETWORK);
    }

    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label("Edit", count, Some(&single_name))),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Open the bulk editor for the selected nodes."
        } else {
            "Open the node properties editor."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::Edit(ids.to_vec()));
    }

    if !multi
        && ui
            .add_enabled(access.edit_nodes, egui::Button::new("Duplicate Node"))
            .on_disabled_hover_text(VIEW_ONLY_NETWORK)
            .on_hover_text("Create a copy of this node nearby with the same settings.")
            .clicked()
    {
        request = Some(NodeMenuRequest::Duplicate(ids[0]));
    }

    let hide_verb = if any_visible { "Hide" } else { "Show" };
    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label(hide_verb, count, None)),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Toggle visibility of the selected nodes on the map."
        } else {
            "Toggle visibility of this node on the map."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::SetHidden(ids.to_vec(), any_visible));
    }

    let enable_verb = if any_enabled { "Disable" } else { "Enable" };
    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label(enable_verb, count, None)),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Toggle whether the selected nodes actively participate in network links."
        } else {
            "Toggle whether this node actively participates in network links."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::SetEnabled(ids.to_vec(), !any_enabled));
    }

    let available_groups = mesh.available_groups();
    let any_has_groups = ids
        .iter()
        .filter_map(|id| mesh.get_node(*id))
        .any(|node| !node.groups.is_empty());
    ui.menu_button("Groups", |ui| {
        if available_groups.is_empty() {
            ui.weak("No groups defined yet");
        } else {
            for group in &available_groups {
                let member_count = ids
                    .iter()
                    .filter_map(|id| mesh.get_node(*id))
                    .filter(|node| node.in_group(&group.id))
                    .count();
                let prefix = if member_count == count {
                    "[x]"
                } else if member_count > 0 {
                    "[-]"
                } else {
                    "[ ]"
                };
                if ui
                    .add_enabled(
                        access.edit_nodes,
                        egui::Button::new(format!("{prefix} {}", group.name)),
                    )
                    .on_disabled_hover_text(VIEW_ONLY_NETWORK)
                    .on_hover_text(if member_count == count {
                        format!("Remove from group \"{}\".", group.name)
                    } else {
                        format!("Add to group \"{}\".", group.name)
                    })
                    .clicked()
                {
                    request = Some(NodeMenuRequest::ToggleGroup(ids.to_vec(), group.id.clone()));
                    ui.close();
                }
            }
        }
        if any_has_groups {
            ui.separator();
            if ui
                .add_enabled(
                    access.edit_nodes,
                    egui::Button::new("Remove from All Groups"),
                )
                .on_disabled_hover_text(VIEW_ONLY_NETWORK)
                .on_hover_text("Clear all group memberships on these nodes.")
                .clicked()
            {
                request = Some(NodeMenuRequest::RemoveFromAllGroups(ids.to_vec()));
                ui.close();
            }
        }
        ui.separator();
        if ui
            .add_enabled(access.edit_catalog, egui::Button::new("Manage Groups…"))
            .on_disabled_hover_text(PUBLISHER_ONLY_CATALOG)
            .on_hover_text("Open the Node Groups Manager window.")
            .clicked()
        {
            request = Some(NodeMenuRequest::OpenGroupsManager);
            ui.close();
        }
    })
    .response
    .on_hover_text("Assign or remove node group memberships.");

    if count == 2
        && super::interface_level::shows(crate::app::InterfaceLevel::Advanced)
        && ui
            .button("Show Independent Paths")
            .on_hover_text(
                "Draw up to three routes between these two nodes that share no \
                 intermediate node: the best solid yellow, alternates dashed cyan and \
                 green. The node you selected first is the source. Stays on the map \
                 until cleared from the map's right-click menu.",
            )
            .clicked()
    {
        request = Some(NodeMenuRequest::ShowIndependentPaths(ids[0], ids[1]));
    }

    if ui
        .add_enabled(
            access.edit_nodes,
            egui::Button::new(node_action_label("Delete", count, Some(&single_name))),
        )
        .on_disabled_hover_text(VIEW_ONLY_NETWORK)
        .on_hover_text(if multi {
            "Permanently remove the selected nodes from the network."
        } else {
            "Permanently remove this node from the network."
        })
        .clicked()
    {
        request = Some(NodeMenuRequest::Delete(ids.to_vec()));
    }

    if request.is_some() {
        ui.close();
    }
    request
}

/// One `Option<f64>` override row of the bulk editor.
///
/// "Apply" arms the row; "Override" then chooses between writing a value and
/// clearing the override so the nodes fall back to their system.
fn bulk_override_row(
    ui: &mut egui::Ui,
    field: &mut BulkOverride,
    label: &str,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    tooltip: &str,
) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut field.apply, "Apply")
            .on_hover_text(format!("Include {label} when you apply this bulk edit."));
        let armed = field.apply;
        ui.add_enabled_ui(armed, |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Unticked clears the override so the system value is used.");
            if field.override_on {
                ui.add(
                    crate::app::ui::slider(&mut field.value, range)
                        .step_by(step)
                        .text(label),
                )
                .on_hover_text(tooltip);
            } else {
                ui.label(label);
                ui.weak("(inherit system)");
            }
        });
        if field.mixed {
            ui.weak(MIXED_VALUE_HINT);
        }
    });
}

/// Antenna-height row of the bulk editor; `field.value` is in meters, shown in `units`.
fn bulk_height_override_row(
    ui: &mut egui::Ui,
    field: &mut BulkOverride,
    units: crate::app::units::UnitSystem,
) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut field.apply, "Apply")
            .on_hover_text("Include antenna height when you apply this bulk edit.");
        ui.add_enabled_ui(field.apply, |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Clear the override to inherit the system height.");
            if field.override_on {
                crate::app::units::height_slider(
                    ui,
                    units,
                    &mut field.value,
                    1.0..=100.0,
                    "Antenna Height",
                    1.0,
                    "Antenna height above the selected reference for all selected nodes.",
                );
            } else {
                ui.label("Antenna Height (inherit system)");
            }
        });
        if field.mixed {
            ui.weak(MIXED_VALUE_HINT);
        }
    });
}

/// Coverage-range row of the bulk editor. Unlike the height row, `field.value` is in
/// kilometers (matching `BulkNodeEdit::coverage_range_km`); the slider works in meters.
fn bulk_distance_override_row(
    ui: &mut egui::Ui,
    field: &mut BulkOverride,
    units: crate::app::units::UnitSystem,
) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut field.apply, "Apply")
            .on_hover_text("Include coverage range when you apply this bulk edit.");
        ui.add_enabled_ui(field.apply, |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Clear the override to inherit the global coverage range.");
            if field.override_on {
                let mut meters = field.value * 1000.0;
                if crate::app::units::distance_slider(
                    ui,
                    units,
                    &mut meters,
                    100.0..=500_000.0,
                    "Coverage Range",
                    "Maximum coverage evaluation distance for all selected nodes.",
                )
                .changed()
                {
                    field.value = meters / 1000.0;
                }
            } else {
                ui.label("Coverage Range (inherit global)");
            }
        });
        if field.mixed {
            ui.weak(MIXED_VALUE_HINT);
        }
    });
}

impl RidgeCastApp {
    /// Bank both editors before a catalog action (the Systems Manager and the node editor). Temporarily detach the
    /// Systems Manager baseline so banking a node cannot discard its gesture.
    pub(crate) fn flush_system_selection_edits(&mut self) {
        let systems_baseline = self.systems_edit_baseline.take();
        self.flush_open_node_edit();
        self.systems_edit_baseline = systems_baseline;
        self.commit_systems_edit();
    }

    /// Captures only an actual built-in insertion. Callers combine this with
    /// their node command so one undo restores both the node and catalog.
    pub(crate) fn materialize_system_command(&mut self, id: &str) -> Option<NetworkCommand> {
        if !self.can_edit_shared_catalog() {
            return None;
        }
        let before = self.mesh.systems.clone();
        (self.mesh.materialize_builtin_system(id) == Some(true)).then(|| {
            NetworkCommand::SystemsChanged {
                before,
                after: self.mesh.systems.clone(),
            }
        })
    }

    /// Worker-prepared choices; warm frames only share the completed array.
    fn azimuth_target_choices(
        &mut self,
        exclude: Option<crate::graph::models::NodeId>,
        ctx: &egui::Context,
    ) -> Option<std::sync::Arc<AzimuthTargets>> {
        self.azimuth_targets
            .frame(&self.mesh, &self.network_document, exclude, ctx)
    }

    /// Returns the terrain-download estimate for the Site Finder's current bounds, or `None`
    /// while one is being computed.
    ///
    /// The estimate runs on a worker; results are keyed by a fingerprint of the bounds, the
    /// terrain-source settings and the terrain data version, so any change invalidates them.
    /// The generation counter lets a superseded worker notice it is stale and stop.
    pub(crate) fn poll_site_finder_terrain_estimate(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<crate::engine::terrain::TerrainRequestEstimate> {
        use std::hash::{Hash, Hasher};

        let bounds = self
            .site_workbench
            .locked_bounds
            .or(self.visible_bounds)
            .map(|bounds| {
                crate::engine::site_finder::required_terrain_bounds(
                    bounds,
                    None,
                    self.coverage_range_m,
                )
            })?;
        let config = self.terrain_manager.config();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for value in [bounds.west, bounds.south, bounds.east, bounds.north] {
            value.to_bits().hash(&mut hasher);
        }
        config.enable_3dep.hash(&mut hasher);
        config.enable_3dep_s3_mirror.hash(&mut hasher);
        config.enable_glo30.hash(&mut hasher);
        config.enable_legacy_skadi_fallback.hash(&mut hasher);
        config
            .three_dep_target_resolution_m
            .to_bits()
            .hash(&mut hasher);
        self.terrain_manager
            .terrain_data_version()
            .hash(&mut hasher);
        let fingerprint = hasher.finish();

        let mut received = None;
        let mut disconnected = false;
        if let Some((_, rx)) = &self.site_finder_terrain_estimate_rx {
            match rx.try_recv() {
                Ok(result) => received = Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => disconnected = true,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((result_fingerprint, estimate)) = received {
            self.site_finder_terrain_estimate = Some((result_fingerprint, estimate));
            self.site_finder_terrain_estimate_rx = None;
        } else if disconnected {
            self.site_finder_terrain_estimate_rx = None;
        }

        if self
            .site_finder_terrain_estimate
            .as_ref()
            .is_some_and(|(estimate_fingerprint, _)| *estimate_fingerprint == fingerprint)
        {
            return self
                .site_finder_terrain_estimate
                .as_ref()
                .map(|(_, estimate)| estimate.clone());
        }

        let request_is_current = self
            .site_finder_terrain_estimate_rx
            .as_ref()
            .is_some_and(|(request_fingerprint, _)| *request_fingerprint == fingerprint);
        if !request_is_current {
            self.site_finder_terrain_estimate_version =
                self.site_finder_terrain_estimate_version.wrapping_add(1);
            let version = self.site_finder_terrain_estimate_version;
            self.site_finder_terrain_estimate_generation
                .store(version, std::sync::atomic::Ordering::Release);
            let terrain = self.terrain_manager.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.site_finder_terrain_estimate_rx = Some((fingerprint, rx));
            let ctx = ctx.clone();
            let generation = self.site_finder_terrain_estimate_generation.clone();
            std::thread::spawn(move || {
                if let Some(estimate) =
                    terrain.estimate_site_finder_terrain_cancellable(bounds, &generation, version)
                    && generation.load(std::sync::atomic::Ordering::Acquire) == version
                {
                    let _ = tx.send((fingerprint, estimate));
                    ctx.request_repaint();
                }
            });
        }
        None
    }

    pub fn show_about_window(&mut self, ui: &mut egui::Ui) {
        if !self.show_about_window {
            return;
        }
        let mut open = self.show_about_window;
        window_layout::fit_to_contents(
            egui::Window::new("About RidgeCast")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.heading("RidgeCast");
                ui.label(env!("CARGO_PKG_DESCRIPTION"));
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                egui::Grid::new("about_build_grid")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Version:");
                        ui.monospace(crate::version::PKG_VERSION);
                        ui.end_row();

                        ui.label("Commit:");
                        ui.monospace(crate::version::GIT_HASH);
                        ui.end_row();

                        ui.label("Commit date:");
                        ui.monospace(crate::version::COMMIT_DATE);
                        ui.end_row();

                        ui.label("Built:");
                        ui.monospace(crate::version::BUILD_DATE);
                        ui.end_row();

                        ui.label("Target:");
                        ui.monospace(format!(
                            "{}/{}",
                            std::env::consts::OS,
                            std::env::consts::ARCH
                        ));
                        ui.end_row();
                    });

                ui.add_space(8.0);
                if ui
                    .add_enabled(
                        self.clipboard_tasks.copy.is_none(),
                        egui::Button::new("Copy build info"),
                    )
                    .on_hover_text("Copy these details for a bug report.")
                    .clicked()
                {
                    self.clipboard_tasks
                        .copy(crate::version::details(), ui.ctx());
                }
            })
        });
        self.show_about_window = open;
    }

    /// Node Sources editor and import launcher.
    ///
    /// Choosing an import resets the shared import flags/channels, then fetches and filters on
    /// a worker thread; results land in `fetched_nodes` and progress in `import_status_logs`.
    /// Nothing replaces the open network until the user accepts them in the Importing Nodes
    /// window.
    pub fn show_node_sources_window(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.show_node_sources_window = false;
            return;
        }
        let feet_first = self.unit_system.prefers_feet();
        if self.show_node_sources_window {
            let mut open = self.show_node_sources_window;
            let mut close_requested = false;
            let mut sources_changed = false;
            window_layout::fit_to_contents(
                egui::Window::new("Node Sources")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(400.0)
                .min_width(360.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::NodeSources);
                    let mut to_remove = None;
                    for (i, source) in self.node_sources.iter_mut().enumerate() {
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("Name:");
                                if ui
                                    .text_edit_singleline(&mut source.name)
                                    .on_hover_text("Descriptive name for this node source feed.")
                                    .changed()
                                {
                                    sources_changed = true;
                                }

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui
                                        .button("X")
                                        .on_hover_text("Remove this node source")
                                        .clicked()
                                    {
                                        to_remove = Some(i);
                                    }
                                    if ui
                                        .checkbox(&mut source.enabled, "Enabled")
                                        .on_hover_text("Enable or disable importing nodes from this source.")
                                        .changed()
                                    {
                                        sources_changed = true;
                                    }
                                });
                            });
                            ui.horizontal(|ui| {
                                ui.label("URL:");
                                if ui
                                    .text_edit_singleline(&mut source.url)
                                    .on_hover_text("URL endpoint for the node source API.")
                                    .changed()
                                {
                                    sources_changed = true;
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("Type:");
                                egui::ComboBox::from_id_salt(format!("source_type_{}", i))
                                    .selected_text(match source.source_type {
                                        NodeSourceType::LetsMeshApi => "LetsMesh API",
                                        NodeSourceType::CoreScopeApi => "CoreScope API",
                                    })
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_value(
                                                &mut source.source_type,
                                                NodeSourceType::LetsMeshApi,
                                                "LetsMesh API",
                                            )
                                            .on_hover_text("LetsMesh REST API format returning node locations and telemetry.")
                                            .changed()
                                        {
                                            sources_changed = true;
                                        }
                                        if ui
                                            .selectable_value(
                                                &mut source.source_type,
                                                NodeSourceType::CoreScopeApi,
                                                "CoreScope API",
                                            )
                                            .on_hover_text("CoreScope network API format for managed sensor and repeater nodes.")
                                            .changed()
                                        {
                                            sources_changed = true;
                                        }
                                    })
                                    .response
                                    .on_hover_text("Protocol and schema format used by this node source endpoint.");
                            });
                        });
                    }
                    if let Some(idx) = to_remove {
                        self.node_sources.remove(idx);
                        sources_changed = true;
                    }

                    ui.separator();
                    ui.label(egui::RichText::new("Import Filters (OR)").strong());
                    ui.horizontal(|ui| {
                        ui.label("Regions:");
                        ui.text_edit_singleline(&mut self.import_filter_regions)
                            .on_hover_text("Comma-delimited list of regions (e.g., PNW, TRG)");
                    });
                    ui.checkbox(&mut self.import_filter_viewport, "In Viewport")
                        .on_hover_text("Include nodes inside the visible map. Nodes can also qualify through another enabled filter.");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.import_filter_distance, "Within")
                            .on_hover_text("Include nodes within the distance below. Nodes can also qualify through another enabled filter.");
                        let mut distance_m = self.import_filter_distance_km * 1000.0;
                        if crate::app::units::distance_slider(
                            ui,
                            self.unit_system,
                            &mut distance_m,
                            0.0..=500_000.0,
                            "of map center",
                            "Maximum distance from the map center for importing nodes.",
                        )
                        .changed()
                        {
                            self.import_filter_distance_km = distance_m / 1000.0;
                        }
                    });

                    ui.separator();
                    ui.label(egui::RichText::new("Role Assignment").strong());

                    egui::Grid::new("role_assignment_grid").show(ui, |ui| {
                        let mut draw_role_dropdown = |label: &str, var: &mut String| {
                            ui.label(label);
                            egui::ComboBox::from_id_salt(format!("role_{}", label))
                                .selected_text(if var == "IGNORE" {
                                    "IGNORE"
                                } else if var.is_empty() {
                                    "Default"
                                } else {
                                    self.mesh
                                        .system_for_selection(var)
                                        .map(|s| s.name.as_str())
                                        .unwrap_or("Default System")
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(var, "IGNORE".to_string(), "IGNORE")
                                        .on_hover_text(format!("Ignore imported nodes with role '{label}'."));
                                    ui.selectable_value(var, "".to_string(), "Default")
                                        .on_hover_text(format!(
                                            "Assign imported nodes with role '{label}' to the default system profile."
                                        ));
                                    for sys in self.mesh.available_systems() {
                                        ui.selectable_value(var, sys.id.clone(), sys.short_string_with(feet_first))
                                            .on_hover_text(format!(
                                                "Assign nodes with role '{label}' to the '{}' system profile.",
                                                sys.name
                                            ));
                                    }
                                })
                                .response
                                .on_hover_text(format!("System profile assigned to imported nodes with role '{label}'."));
                            ui.end_row();
                        };
                        draw_role_dropdown("Repeater", &mut self.import_role_system_repeater);
                        draw_role_dropdown("Room", &mut self.import_role_system_room);
                        draw_role_dropdown("Companion", &mut self.import_role_system_companion);
                        draw_role_dropdown("Sensor", &mut self.import_role_system_sensor);
                    });

                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.label("Region-less Nodes:")
                            .on_hover_text("If regions are specified above, determines how to handle nodes that don't report any region.");
                        let has_regions = !self.import_filter_regions.trim().is_empty();
                        ui.add_enabled_ui(has_regions, |ui| {
                            egui::ComboBox::from_id_salt("regionless_dropdown")
                                .selected_text(if self.import_keep_regionless {
                                    "Always Keep"
                                } else {
                                    "Always Drop"
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.import_keep_regionless, true, "Always Keep")
                                        .on_hover_text("Keep and import nodes even if they do not specify a region.");
                                    ui.selectable_value(&mut self.import_keep_regionless, false, "Always Drop")
                                        .on_hover_text("Drop nodes that do not specify a region when region filtering is active.");
                                })
                                .response
                                .on_hover_text("How to handle nodes that lack regional metadata when region filtering is active.");
                        });
                    });

                    ui.separator();

                    if ui
                        .button("+ Add Source")
                        .on_hover_text("Add a new node source URL")
                        .clicked()
                    {
                        self.node_sources.push(NodeSource {
                            name: "New Source".to_string(),
                            url: "https://".to_string(),
                            source_type: NodeSourceType::LetsMeshApi,
                            enabled: true,
                        });
                        sources_changed = true;
                    }

                    ui.separator();
                    show_import_group_picker_ui(
                        ui,
                        "node_sources_group_picker",
                        &self.mesh,
                        &mut self.online_import_group_target,
                        None,
                    );

                    ui.separator();
                    ui.label(egui::RichText::new("WARNING!").color(egui::Color32::RED).strong());
                    ui.label("Importing fetches data first. Your current network stays open until you accept the fetched nodes.");
                    ui.label("Downloaded data will be cached locally to speed up future imports.");
                    ui.label("Before replacing unsaved work, you can save it, choose not to save, or cancel.");

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("Close")
                            .on_hover_text("Close without importing")
                            .clicked()
                        {
                            close_requested = true;
                        }

                        let mut force_fetch = false;
                        let mut start_import = false;

                        let busy = self.importing_nodes.load(std::sync::atomic::Ordering::Relaxed);
                        if ui.add_enabled(!busy, egui::Button::new("Import (Use Cache)"))
                            .on_hover_text("Import with the filters shown here. Reuse cached source data when available.")
                            .on_disabled_hover_text("Finish or cancel the current import first.")
                            .clicked() {
                            close_requested = true;
                            force_fetch = false;
                            start_import = true;
                        }

                        if ui.add_enabled(!busy, egui::Button::new("Import (Force Fresh)"))
                            .on_hover_text("Fetch fresh source data, then import with the filters shown here.")
                            .on_disabled_hover_text("Finish or cancel the current import first.")
                            .clicked() {
                            close_requested = true;
                            force_fetch = true;
                            start_import = true;
                        }

                        if start_import {
                            self.document_save.source_import_epoch = Some(self.network_document.epoch);
                            // Cancel any previous job, then give this one a fresh cancellation
                            // flag and fresh result slots so a late finisher cannot write into them.
                            self.import_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            self.import_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            self.importing_nodes.store(true, std::sync::atomic::Ordering::Relaxed);
                            self.fetched_nodes = std::sync::Arc::new(std::sync::Mutex::new(None));
                            self.fetch_error = std::sync::Arc::new(std::sync::Mutex::new(None));
                            self.import_status_logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

                            let job = crate::app::node_source_import::NodeSourceImportJob {
                                sources: self.node_sources.clone(),
                                cache_dir: crate::app::config::CacheLayout::resolve(Some(
                                    &self.active_cache_root,
                                ))
                                .node_sources,
                                force_fetch,
                                download_generation: crate::engine::download_tracker::current_download_generation(),
                                filters: crate::app::node_source_import::NodeImportFilters {
                                    regions: self.import_filter_regions.clone(),
                                    viewport: self.import_filter_viewport,
                                    distance: self.import_filter_distance,
                                    distance_km: self.import_filter_distance_km,
                                    keep_regionless: self.import_keep_regionless,
                                    visible_bounds: self.visible_bounds,
                                    system_repeater: self.import_role_system_repeater.clone(),
                                    system_room: self.import_role_system_room.clone(),
                                    system_companion: self.import_role_system_companion.clone(),
                                    system_sensor: self.import_role_system_sensor.clone(),
                                },
                                cancel: self.import_cancel.clone(),
                                logs: self.import_status_logs.clone(),
                                fetched_nodes: self.fetched_nodes.clone(),
                            };
                            std::thread::spawn(move || crate::app::node_source_import::run(job));
                        }
                    });
                }));

            self.show_node_sources_window = open && !close_requested;
            if sources_changed {
                self.save_node_sources();
            }
        }
    }

    /// Progress window for a running node-source import. The worker owns the shared result
    /// slots; the UI only `try_lock`s them so a busy worker never stalls a frame.
    /// "Use Imported Network" stages the nodes and goes through the unsaved-work check.
    pub fn show_importing_nodes_window(&mut self, ui: &mut egui::Ui) {
        let is_importing = self
            .importing_nodes
            .load(std::sync::atomic::Ordering::Relaxed);
        if is_importing {
            if self.is_online_network() {
                self.import_cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.fetched_nodes = Default::default();
                return;
            }
            let result_summary = self.fetched_nodes.try_lock().ok().and_then(|result| {
                result.as_ref().map(|result| {
                    (
                        result.nodes.len(),
                        result.loaded_sources,
                        result.failed_sources,
                        result.offline_sources,
                    )
                })
            });
            let finished = result_summary.is_some();
            let available = result_summary.is_some_and(|(nodes, _, _, _)| nodes > 0);
            let import_status_logs = self.import_status_logs.clone();
            let mut open = true;
            let mut cancel_clicked = false;
            let mut use_imported_clicked = false;
            window_layout::fit_to_contents(
                egui::Window::new("Importing Nodes")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(520.0)
                .min_width(400.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body_with_footer(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some((nodes, loaded, failed, offline)) = result_summary {
                            let status = match (nodes, loaded, failed, offline) {
                                (0, 0, 0, 0) => "No node sources enabled.".into(),
                                (0, 0, _, _) => "No node source could be loaded.".into(),
                                (0, _, _, _) => "No nodes matched the selected filters.".into(),
                                (_, _, 0, 0) => format!("Loaded {nodes} matching nodes."),
                                _ => format!("Partial import: loaded {nodes} matching nodes."),
                            };
                            ui.label(status);
                            if failed > 0 || offline > 0 {
                                ui.weak(format!("{failed} source(s) failed, {offline} skipped offline."));
                            }
                        } else {
                            ui.spinner();
                            ui.label("Fetching data from node sources...");
                        }
                    });
                    ui.add_space(10.0);
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if let Ok(logs) = import_status_logs.try_lock() {
                                for log in logs.iter() {
                                    ui.label(log);
                                }
                            }
                        });
                    if available {
                        ui.separator();
                        show_import_group_picker_ui(
                            ui,
                            "importing_nodes_group_picker",
                            &self.mesh,
                            &mut self.online_import_group_target,
                            None,
                        );
                    }
                }, |ui| {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(if finished { "Close" } else { "Cancel" })
                            .on_hover_text("Cancel this operation and close dialog")
                            .clicked()
                        {
                            cancel_clicked = true;
                        }
                        if ui
                            .add_enabled(available, egui::Button::new("Use Imported Network"))
                            .on_hover_text("Replace the current network with the fetched nodes after checking for unsaved work. A failed or empty import keeps the current network.")
                            .on_disabled_hover_text(if finished { "There are no matching nodes to use. See source outcomes above." } else { "Wait for the import to finish." })
                            .clicked()
                        {
                            use_imported_clicked = true;
                        }
                    });
                    if !finished {
                        ui.ctx().request_repaint(); // ensure spinner updates
                    }
                }));
            if cancel_clicked {
                self.import_cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.fetched_nodes = Default::default();
            } else if use_imported_clicked {
                let mut nodes_to_add = None;
                if let Ok(mut lock) = self.fetched_nodes.try_lock()
                    && let Some(result) = lock.take()
                {
                    nodes_to_add = Some(result.nodes);
                }

                if let Some(nodes) = nodes_to_add {
                    if self.document_save.source_import_epoch != Some(self.network_document.epoch) {
                        self.error_dialog = Some("The document changed while downloading nodes. Its work was retained; retry the import.".into());
                    } else if nodes.is_empty() {
                        self.error_dialog = Some("No nodes were imported. Your current network was retained; check the source errors and filters, then retry.".into());
                    } else {
                        self.document_save.staged_nodes = Some(nodes);
                        self.request_document_transition(
                            ui.ctx(),
                            crate::app::network_document::DocumentTransition::SourceImport,
                        );
                    }
                }
                self.importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
            if !open {
                self.import_cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.importing_nodes
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                self.fetched_nodes = Default::default();
            }
        }
    }

    /// Land Cover settings window. Apply a clutter height after its drag settles.
    pub fn show_land_cover_settings(&mut self, ui: &mut egui::Ui) {
        if self.show_land_cover_settings {
            let mut open = self.show_land_cover_settings;
            let mut propagation_changed = false;
            let height_draft = self.clutter_height_draft.take();
            window_layout::fit_to_contents(
                egui::Window::new("Land Cover Settings")
                .open(&mut open)
                .collapsible(false)
                .default_width(460.0)
                .min_width(380.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::LandCover);
                    ui.label("NLCD (US) / WorldCover (Global) land cover data adds");
                    ui.label("clutter height to profiles, improving propagation accuracy.");
                    ui.add_space(5.0);

                    if ui
                        .checkbox(
                            &mut self.land_cover_config.enabled,
                            "Enable Land Cover in Propagation",
                        )
                        .on_hover_text(
                            "Add class-specific vegetation and building clutter to ITM calculations. The terrain-diffraction approximation uses bare-earth profiles and does not apply an endpoint-clutter correction.",
                        )
                        .changed()
                    {
                        propagation_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut self.show_land_cover_overlay,
                            "Show Land Cover Overlay on Map",
                        )
                        .on_hover_text(
                            "Show cached NLCD or WorldCover classes on the map. The same visibility control is available in Map Settings.",
                        )
                        .changed()
                    {
                        self.save_map_settings();
                        ui.ctx().request_repaint();
                    }

                    if self.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                        && self.propagation_settings.itm_dsm.enabled()
                    {
                        if ui
                            .checkbox(
                                &mut self.show_dsm_overlay,
                                "Show cached LiDAR hillshade on map",
                            )
                            .on_hover_text(
                                "Draw the actual cached contextual LiDAR areas used by ITM as gray hillshade. Node areas are regular rectangles around bounded land-cover blobs; link areas are oriented rectangles around eligible paths. Transparent areas have not been cached. Viewing the layer never queries a catalog or downloads LiDAR.",
                            )
                            .changed()
                        {
                            self.save_map_settings();
                            ui.ctx().request_repaint();
                        }
                        let status = crate::engine::itm_dsm::cache_status();
                        ui.small(format!(
                            "{} persistent surface(s), {} decoded now",
                            status.indexed_surfaces, status.decoded_surfaces
                        ))
                        .on_hover_text(format!(
                            "Stored origins: {} blob · {} link · {} legacy/unclassified\nAttributed disk: {:.1} MiB blob · {:.1} MiB link · {:.1} MiB context · {:.1} MiB unclassified\nMemory hits: {} · disk hits: {} · covering-area reuses: {} · builds: {} · failures: {}\nLast activity: {}",
                            status.blob_surfaces,
                            status.link_surfaces,
                            status.unclassified_surfaces,
                            status.disk_blob_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_link_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_context_bytes as f64 / (1024.0 * 1024.0),
                            status.disk_unclassified_bytes as f64 / (1024.0 * 1024.0),
                            status.memory_hits,
                            status.disk_hits,
                            status.coverage_reuses,
                            status.builds,
                            status.failures,
                            status.last_event,
                        ));
                    }

                    ui.add_space(5.0);
                    ui.separator();
                    ui.strong("Clutter Heights by Class");
                    ui.add_space(3.0);

                    for class in crate::engine::landcover::LandCoverClass::all() {
                        let class_val = *class as u8;
                        let applied = self.land_cover_config.clutter_heights.get(&class_val)
                            .copied().unwrap_or_else(|| class.default_clutter_height());
                        let mut height = height_draft.filter(|(id, _)| *id == class_val)
                            .map_or(applied, |(_, value)| value);

                        let color = class.color();
                        let swatch = egui::Color32::from_rgba_unmultiplied(color[0], color[1], color[2], 255);

                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                            ui.painter().rect_filled(rect, 2.0, swatch);

                            let slider = crate::app::units::height_slider(
                                ui,
                                self.unit_system,
                                &mut height,
                                0.0..=30.0,
                                class.label(),
                                0.5,
                                "Clutter height added to terrain wherever this land-cover class is present.",
                            );
                            if slider.dragged() {
                                self.clutter_height_draft = Some((class_val, height));
                            } else if (slider.drag_stopped() || slider.changed()) && height != applied {
                                self.land_cover_config.clutter_heights.insert(class_val, height);
                                propagation_changed = true;
                            }
                        });
                    }

                    ui.add_space(5.0);
                    if ui
                        .button("Reset to Defaults")
                        .on_hover_text(
                            "Restore the recommended clutter height for every land-cover class.",
                        )
                        .clicked()
                    {
                        self.land_cover_config = crate::engine::landcover::LandCoverConfig {
                            worldcover_sources: self.land_cover_config.worldcover_sources.clone(),
                            enabled: self.land_cover_config.enabled,
                            ..Default::default()
                        };
                        self.clutter_height_draft = None;
                        propagation_changed = true;
                    }
                }));
            self.show_land_cover_settings = open;
            if !open {
                self.clutter_height_draft = None;
            }
            if propagation_changed {
                self.save_local_sources();
                self.refresh_propagation_results(ui.ctx());
            }
        } else {
            self.clutter_height_draft = None;
        }
    }

    /// Reconciles the single-node editor's undo baseline with the editor itself.
    ///
    /// The map panel draws before this window and can close or retarget the
    /// editor, so the baseline is kept beside `editing_node` rather than inside
    /// it. A session that has ended commits one [`NetworkCommand::NodeEdited`]
    /// covering everything the window wrote through; a session that has just
    /// started records the profile it found.
    fn settle_node_edit(&mut self, ctx: &egui::Context) {
        let open_id = self.editing_node.as_ref().map(|(id, ..)| *id);
        if self.node_edit_baseline.as_ref().map(|(id, _)| *id) == open_id {
            return;
        }
        self.node_attribute_edit = None;
        self.node_group_editor = Default::default();
        self.node_editor_new_group_draft.clear();

        if let Some((id, before)) = self.node_edit_baseline.take()
            && let Some(after) = self.mesh.get_node(id).cloned()
            && after != before
        {
            let rf_changed = before.rf_properties_changed(&after);
            self.push_command(NetworkCommand::NodeEdited { before, after });
            self.save_network();
            if rf_changed {
                self.trigger_recalculation(ctx, Some(id));
                self.trigger_coverage_for_selection(ctx, false);
            }
        }

        self.node_edit_baseline =
            open_id.and_then(|id| self.mesh.get_node(id).map(|node| (id, node.clone())));
    }

    fn poll_clipboard_tasks(&mut self) {
        self.clipboard_tasks.sync_editor(
            self.network_document.epoch,
            self.editing_node.as_ref().map(|(id, ..)| *id),
        );
        if let Some(Err(error)) = self.clipboard_tasks.poll_copy() {
            self.error_dialog = Some(error);
        }
        if let Some((request, result)) = self.clipboard_tasks.poll_paste()
            && request.accepts(
                self.network_document.epoch,
                self.clipboard_tasks.session,
                self.editing_node.as_ref(),
                self.mesh.get_node(request.before.id),
            )
        {
            match result {
                Ok((lat, lon)) => {
                    if let Some((_, node, _)) = self.editing_node.as_mut() {
                        node.lat = lat;
                        node.lon = lon;
                    }
                }
                Err(error) => self.error_dialog = Some(error),
            }
        }
    }

    /// Single-node editor. Returns the window rect (for anchoring the companion guide), or
    /// `None` when no editor is open.
    ///
    /// `editing_node` holds `(id, working copy, last copy synced to the mesh)`. Edits write
    /// through to the mesh every frame the copy differs from `last_synced`, and a change made
    /// elsewhere (drag, undo) is adopted rather than overwritten. Attribute changes are
    /// recorded when the edit finishes. Other changes settle with the editor session.
    /// Recalculation is triggered only when RF-relevant properties changed.
    pub fn show_edit_node_window(&mut self, ui: &mut egui::Ui) -> Option<egui::Rect> {
        if !self.can_edit_shared_nodes() {
            self.editing_node = None;
            self.node_edit_baseline = None;
            self.node_attribute_edit = None;
            self.poll_clipboard_tasks();
            return None;
        }
        let edit_catalog = self.can_edit_shared_catalog();
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::NodeEditor),
            || {
                let feet_first = self.unit_system.prefers_feet();
                // Called every frame, including while the editor is closed. Replies
                // only update its working copy after checking session and live state.
                self.poll_clipboard_tasks();
                let node_editor_open =
                    self.editing_node.is_some() || self.bulk_editing_nodes.is_some();
                self.node_guide
                    .sync(node_editor_open, self.node_guide_auto_show);
                // Once for a session the map ended after this window last drew, and
                // again below for one the close button ends during this frame.
                self.settle_node_edit(ui.ctx());
                let mut window_rect = None;
                if let Some((orig_id, mut node, mut last_synced)) = self.editing_node.take() {
                    if node == last_synced
                        && let Some(current) = self.mesh.get_node(orig_id)
                        && *current != last_synced
                    {
                        if current.attributes != last_synced.attributes {
                            self.node_attribute_edit = None;
                        }
                        node = current.clone();
                        last_synced = node.clone();
                    }
                    let mut is_open = true;
                    let mut to_remove = false;
                    let mut builtin_selection = None;
                    let mut inline_create_group = false;
                    let mut attribute_edit_finished = true;

                    // Gathered up front because the window closure borrows `self`
                    // mutably; every other unit is a candidate azimuth target.
                    let azimuth_targets = self.azimuth_target_choices(Some(node.id), ui.ctx());
                    let node_system = node
                        .system_id
                        .as_ref()
                        .and_then(|id| self.mesh.get_system(id))
                        .cloned()
                        .unwrap_or_else(crate::graph::models::SystemProfile::legacy_default);
                    let target_position = node
                        .antenna_azimuth_target_id
                        .filter(|id| *id != node.id)
                        .and_then(|id| self.mesh.get_node(id))
                        .map(|target| (target.lat, target.lon));

                    let shown = window_layout::fit_to_contents(
                egui::Window::new(format!(
                "Edit {}",
                node.active_name()
            ))
            .id(egui::Id::new(format!("edit_node_{}", orig_id)))
            .open(&mut is_open)
            .default_width(480.0)
            .min_width(400.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Site Parameters").strong());
                    let guide_button = ui.button("Guide").on_hover_text(
                        "Open the Node Editor Companion Guide. It explains radio parameters, antenna overrides, and bulk editing.",
                    );
                    if guide_button.clicked() {
                        self.node_guide.reopen(Some(guide_button.id));
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut node.name)
                        .on_hover_text("Full descriptive name of this site or station.");
                });
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                if advanced {
                    ui.horizontal(|ui| {
                        ui.label("Shortname:");
                        let generated =
                            crate::graph::models::shortname_outcome(&node.name, &self.shortname);
                        let mut current = node.shortname.clone().unwrap_or_default();

                        let response = ui
                            .add(egui::TextEdit::singleline(&mut current).hint_text(&generated.text))
                            .on_hover_text("Abbreviated node name used in compact views and diagrams (leave empty to use generated shortname).");

                        if response.changed() {
                            if current.trim().is_empty() {
                                node.shortname = None;
                            } else {
                                node.shortname = Some(current);
                            }
                        }
                        if node.shortname.is_none() && !generated.fits {
                            ui.weak(format!(
                                "{} characters, over the target of {}",
                                generated.graphemes, self.shortname.max_len
                            ))
                            .on_hover_text(
                                "No approved abbreviation gets this name down to the Target Shortname \
                                 Length, so the closest version is shown. Type a shortname, or choose \
                                 a fallback in Settings.",
                            );
                        }
                    });
                }

                ui.horizontal(|ui| {
                    ui.checkbox(&mut node.enabled, "Enabled")
                        .on_hover_text("Include this node in network calculations and coverage.");
                    ui.checkbox(&mut node.hidden, "Hidden")
                        .on_hover_text("Hide this node on the map and exclude it from coverage. An enabled node can still appear in network analysis.");
                });
                if advanced {
                    attribute_edit_finished = node_attributes::show(
                        ui,
                        orig_id,
                        &mut node.attributes,
                        &mut self.node_attribute_edit,
                    );

                    ui.separator();
                    ui.heading("Analysis");
                }

                ui.checkbox(&mut node.is_backbone, "Backbone Hub")
                    .on_hover_text("Treat this site as a hub when checking which radios can reach the core of your network. This affects analysis reports without changing RF coverage.");

                if advanced {
                    ui.horizontal(|ui| {
                        ui.label("Risk Groups:")
                            .on_hover_text("Nodes in the same risk group are considered likely to fail together during path analysis.");
                        let mut risk_groups_str = node.shared_risk_groups.join(", ");
                        if ui
                            .text_edit_singleline(&mut risk_groups_str)
                            .on_hover_text("Comma-separated list of common failure domains or risk group identifiers.")
                            .changed()
                        {
                            node.shared_risk_groups = risk_groups_str
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                        }
                    });
                }

                ui.separator();
                ui.push_id("node_group_editor", |ui| {
                    if !self.node_group_editor.show_header(ui, !node.groups.is_empty()) {
                        return;
                    }
                    self.node_group_editor.show_picker(ui, &self.mesh.available_groups(), &mut node);
                    if !edit_catalog {
                        ui.weak("Choose an existing group.").on_hover_text(PUBLISHER_ONLY_CATALOG);
                        return;
                    }
                    ui.horizontal(|ui| {
                        let draft_resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.node_editor_new_group_draft)
                                    .desired_width(160.0)
                                    .hint_text("New group name…"),
                            )
                            .on_hover_text("Enter a name to create a new group and assign this node to it.");
                        let has_draft = !self.node_editor_new_group_draft.trim().is_empty();
                        if has_draft
                            && draft_resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            inline_create_group = true;
                        }
                        if ui
                            .add_enabled(has_draft, egui::Button::new("+ Add Group"))
                            .on_hover_text("Create the new group and add this node to it.")
                            .on_disabled_hover_text("Enter a group name first.")
                            .clicked()
                        {
                            inline_create_group = true;
                        }
                        if ui
                            .button("Manage Groups…")
                            .on_hover_text("Open the Node Groups Manager window.")
                            .clicked()
                        {
                            self.show_node_groups_window = true;
                        }
                    });
                });

                ui.horizontal(|ui| {
                    ui.label("Node Role:");
                    egui::ComboBox::from_id_salt("node_type_combo")
                        .selected_text(node.node_type.label())
                        .show_ui(ui, |ui| {
                            for role in crate::graph::models::NodeType::ALL {
                                ui.selectable_value(
                                    &mut node.node_type,
                                    role.clone(),
                                    role.label(),
                                );
                            }
                        });
                })
                .response
                .on_hover_text("Users do not link directly to other Users, only to Repeaters.");

                if node.node_type == crate::graph::models::NodeType::Marker {
                    ui.horizontal(|ui| {
                        ui.label("Icon:");
                        let mut icon = node
                            .marker_icon
                            .unwrap_or(crate::graph::models::MarkerIcon::Pin);
                        let mut changed = false;
                        egui::ComboBox::from_id_salt("marker_icon_combo")
                            .selected_text(icon.label())
                            .show_ui(ui, |ui| {
                                for choice in crate::graph::models::MarkerIcon::ALL {
                                    if ui
                                        .selectable_value(&mut icon, *choice, choice.label())
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                }
                            });
                        if changed {
                            node.marker_icon = Some(icon);
                        }
                    });
                }

                ui.horizontal(|ui| {
                    ui.label("Latitude:");
                    ui.add(crate::app::ui::drag_value(&mut node.lat).speed(0.0001))
                        .on_hover_text("Node latitude in decimal degrees.");
                    ui.label("Longitude:");
                    ui.add(crate::app::ui::drag_value(&mut node.lon).speed(0.0001))
                        .on_hover_text("Node longitude in decimal degrees.");

                    if ui
                        .add_enabled(self.clipboard_tasks.copy.is_none(), egui::Button::new("Copy"))
                        .on_hover_text("Copy these coordinates to the clipboard")
                        .clicked()
                    {
                        self.clipboard_tasks.copy(format!("{}, {}", node.lat, node.lon), ui.ctx());
                    }

                    if ui
                        .add_enabled(self.clipboard_tasks.paste.is_none(), egui::Button::new("Paste"))
                        .on_hover_text("Paste coordinates from clipboard (latitude, longitude)")
                        .clicked()
                    {
                        self.clipboard_tasks.paste(ClipboardPasteRequest {
                            epoch: self.network_document.epoch,
                            session: self.clipboard_tasks.session,
                            before: node.clone(),
                        }, ui.ctx());
                    }
                });

                let mut selected_system = node
                    .system_id
                    .clone()
                    .unwrap_or_else(|| "Default System".to_string());

                if node.node_type != crate::graph::models::NodeType::Marker {
                    ui.horizontal(|ui| {
                        ui.label("System Profile:");
                        let display_text = self
                            .mesh
                            .system_for_selection(&selected_system)
                            .map(|s| s.short_string_with(feet_first))
                            .unwrap_or_else(|| selected_system.clone());

                        egui::ComboBox::from_id_salt("node_system_combo")
                            .selected_text(display_text)
                            .show_ui(ui, |ui| {
                                for sys in self.mesh.available_systems().into_iter().filter(|sys| edit_catalog || self.mesh.get_system(&sys.id).is_some()) {
                                    if ui
                                        .selectable_value(
                                            &mut selected_system,
                                            sys.id.clone(),
                                            sys.short_string_with(feet_first),
                                        )
                                        .on_hover_text(format!(
                                            "Use {} (ID: {}). A built-in adds an editable network copy when needed.",
                                            sys.name, sys.id
                                        ))
                                        .clicked()
                                    {
                                        node.system_id = Some(selected_system.clone());
                                        if self.mesh.get_system(&selected_system).is_none() {
                                            builtin_selection = Some(selected_system.clone());
                                        }
                                    }
                                }
                            })
                            .response
                            .on_hover_text(if edit_catalog {
                                "Choose a network or built-in radio profile. Inherited values include power, antenna and receiver settings."
                            } else {
                                "Choose an existing shared radio profile. Ask the publisher to add a profile if it is missing."
                            });
                    });
                    ui.weak(if self.is_online_network() {
                        "Checked overrides replace profile values. Use Save Online to send your site changes to the host."
                    } else {
                        "Checked overrides replace profile values. Edits update the open project as you work. Save the network to keep them in the file."
                    });
                    let mut tx_power = node.tx_power_dbm.unwrap_or(node_system.tx_power_dbm);
                    let mut tx_override = node.tx_power_dbm.is_some();
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut tx_override, "Override")
                            .on_hover_text("Override system transmit power for this specific node.");
                        if tx_override {
                            ui.add(
                                crate::app::ui::slider(&mut tx_power, 0.0..=50.0)
                                    .step_by(1.0)
                                    .text("TX Power (dBm)"),
                            )
                            .on_hover_text("Transmitter output power in decibels relative to one milliwatt (dBm).");
                            // dBm to watts.
                            let w = 10.0_f64.powf((tx_power - 30.0) / 10.0);
                            if w < 1.0 {
                                ui.label(format!("({:.0} mW)", w * 1000.0));
                            } else {
                                ui.label(format!("({:.1} W)", w));
                            }
                            node.tx_power_dbm = Some(tx_power);
                        } else {
                            ui.label(format!("TX Power: {tx_power:.1} dBm (profile)"));
                            node.tx_power_dbm = None;
                        }
                    });

                    if super::interface_level::shows(crate::app::InterfaceLevel::Advanced) {
                        let mut rx_sens = node.rx_sensitivity_dbm.unwrap_or(node_system.rx_sensitivity_dbm);
                        let mut rx_override = node.rx_sensitivity_dbm.is_some();
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut rx_override, "Override")
                                .on_hover_text("Override system receiver sensitivity for this specific node.");
                            if rx_override {
                                ui.add(
                                    crate::app::ui::slider(&mut rx_sens, -120.0..=0.0)
                                        .step_by(1.0)
                                        .text("RX Sensitivity (dBm)"),
                                )
                                .on_hover_text("Minimum received signal power in dBm required for successful reception.");
                                node.rx_sensitivity_dbm = Some(rx_sens);
                            } else {
                                ui.label(format!("RX Sensitivity: {rx_sens:.1} dBm (profile)"));
                                node.rx_sensitivity_dbm = None;
                            }
                        });
                    }

                    let mut gain = node.antenna_gain_dbi.unwrap_or(node_system.antenna_gain_dbi);
                    let mut gain_override = node.antenna_gain_dbi.is_some();
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut gain_override, "Override")
                            .on_hover_text("Override system antenna gain for this specific node.");
                        if gain_override {
                            ui.add(
                                crate::app::ui::slider(&mut gain, 0.0..=30.0)
                                    .step_by(1.0)
                                    .text("Antenna Gain (dBi)"),
                            )
                            .on_hover_text("Peak antenna gain in isotropic decibels (dBi).");
                            node.antenna_gain_dbi = Some(gain);
                        } else {
                            ui.label(format!("Antenna Gain: {gain:.1} dBi (profile)"));
                            node.antenna_gain_dbi = None;
                        }
                    });

                    let mut height = node.antenna_height_agl.unwrap_or(node_system.antenna_height_agl);
                    let mut height_override = node.antenna_height_agl.is_some();
                    let inherited_reference = node_system.antenna_height_reference;
                    let mut reference = node
                        .antenna_height_reference
                        .unwrap_or(inherited_reference);
                    let height_label = if advanced {
                        format!("Antenna Height {}", reference.suffix())
                    } else {
                        "Antenna Height".into()
                    };
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut height_override, "Override")
                            .on_hover_text("Override system antenna height for this specific node.");
                        if height_override {
                            crate::app::units::height_slider(
                                ui,
                                self.unit_system,
                                &mut height,
                                1.0..=100.0,
                                &height_label,
                                1.0,
                                match reference {
                                    crate::graph::models::HeightReference::Ground => {
                                        "Antenna height above bare ground."
                                    }
                                    crate::graph::models::HeightReference::Surface => {
                                        "Antenna height above the modeled or surveyed surface."
                                    }
                                },
                            );
                            node.antenna_height_agl = Some(height);
                        } else {
                            ui.label(format!("{}: {} (profile)", height_label, self.unit_system.height(height)));
                            node.antenna_height_agl = None;
                        }
                    });
                    if advanced {
                        // The reference is a separate override from the number, so a
                        // node can sit on a roof while still inheriting the system's
                        // mast height. It gets its own checkbox rather than treating
                        // "same as the system" as inheritance: a node pinned to
                        // Ground must stay on the ground when the system later
                        // moves to Surface.
                        let mut reference_override = node.antenna_height_reference.is_some();
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut reference_override, "Override")
                                .on_hover_text(
                                    "Pin this node's height reference instead of following \
                                     the system's, so a later system change leaves it alone.",
                                )
                                .changed()
                            {
                                node.antenna_height_reference =
                                    reference_override.then_some(reference);
                            }
                            ui.label("Measured from")
                                .on_hover_text(crate::graph::models::HeightReference::Surface.description());
                            if reference_override {
                                egui::ComboBox::from_id_salt("node_height_reference")
                                    .selected_text(reference.label())
                                    .show_ui(ui, |ui| {
                                        for option in crate::graph::models::HeightReference::ALL {
                                            ui.selectable_value(&mut reference, option, option.label())
                                                .on_hover_text(option.description());
                                        }
                                    });
                                node.antenna_height_reference = Some(reference);
                            } else {
                                ui.label(inherited_reference.label())
                                    .on_hover_text(inherited_reference.description());
                                ui.weak("(inherited)");
                            }
                        });

                        // The antenna pattern overrides as a group: the node either
                        // inherits the system's antenna outright or supplies its own
                        // directivity, azimuth and front-to-back ratio.
                        let mut pattern_override = node.antenna_directional.is_some();
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut pattern_override, "Override")
                                .on_hover_text(
                                    "Give this node its own antenna pattern instead of \
                                 inheriting the system's.",
                                )
                                .changed()
                            {
                                if pattern_override {
                                    node.antenna_directional = Some(node_system.antenna_directional);
                                    node.antenna_azimuth_deg = Some(
                                        node.antenna_azimuth_deg
                                            .unwrap_or(node_system.antenna_azimuth_deg),
                                    );
                                    node.antenna_front_to_back_db =
                                        Some(node_system.antenna_front_to_back_db);
                                    node.antenna_azimuth_target_id =
                                        node_system.antenna_azimuth_target_id;
                                } else {
                                    node.antenna_directional = None;
                                    node.antenna_azimuth_deg = None;
                                    node.antenna_front_to_back_db = None;
                                    node.antenna_azimuth_target_id = None;
                                }
                            }

                            if pattern_override {
                                let mut directional = node.antenna_directional.unwrap_or(false);
                                if ui
                                    .checkbox(&mut directional, "Directional antenna")
                                    .on_hover_text(DIRECTIONAL_TOOLTIP)
                                    .changed()
                                {
                                    node.antenna_directional = Some(directional);
                                    if !directional {
                                        node.antenna_azimuth_target_id = None;
                                    }
                                }
                            } else {
                                ui.label("Antenna Pattern")
                                    .on_hover_text(DIRECTIONAL_TOOLTIP);
                                ui.weak(if node_system.antenna_directional {
                                    "(inherited: directional)"
                                } else {
                                    "(inherited: omnidirectional)"
                                });
                            }
                        });

                        if node.antenna_directional == Some(true) {
                            let mut azimuth = node.antenna_azimuth_deg.unwrap_or(0.0);
                            let mut target = node.antenna_azimuth_target_id;
                            let mut front_to_back = node
                                .antenna_front_to_back_db
                                .unwrap_or(crate::graph::models::DEFAULT_FRONT_TO_BACK_DB);
                            let live_bearing = target_position
                                .map(|(lat, lon)| {
                                    crate::graph::models::bearing_deg(node.lat, node.lon, lat, lon)
                                });

                            let salt = format!("node_directional_antenna_{}", orig_id);
                            ui.indent(&salt, |ui| {
                                directional_antenna_ui(
                                    ui,
                                    &salt,
                                    &mut azimuth,
                                    &mut target,
                                    &mut front_to_back,
                                    azimuth_targets.as_deref().map(Vec::as_slice),
                                    live_bearing,
                                );
                            });

                            node.antenna_azimuth_deg = Some(azimuth);
                            node.antenna_azimuth_target_id = target;
                            node.antenna_front_to_back_db = Some(front_to_back);
                        }

                        ui.add(
                            crate::app::ui::slider(&mut node.antenna_elevation_deg, -90.0..=90.0)
                                .step_by(1.0)
                                .text("Antenna Tilt (deg)"),
                        )
                        .on_hover_text(TILT_TOOLTIP);
                        ui.push_id(("node_rf_response", orig_id, self.network_document.epoch), |ui| {
                            crate::app::ui::rf_settings::antenna_response_ui(
                                ui,
                                &mut node.antenna_vertical_response,
                                &mut node.antenna_pattern,
                            );
                        });
                        ui.separator();

                        let mut range_m = node.coverage_range_m.unwrap_or(self.coverage_range_m);
                        let mut range_override = node.coverage_range_m.is_some();
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut range_override, "Override")
                                .on_hover_text("Override the global coverage range for this specific node.");
                            if range_override {
                                crate::app::units::distance_slider(
                                    ui,
                                    self.unit_system,
                                    &mut range_m,
                                    100.0..=500_000.0,
                                    "Coverage Range",
                                    "Maximum distance to evaluate coverage for this node.",
                                );
                                node.coverage_range_m = Some(range_m);
                            } else {
                                ui.label(format!("Coverage Range: {}", self.unit_system.distance(range_m)));
                                node.coverage_range_m = None;
                            }
                        });
                    }
                }

                if advanced {
                    // --- Range Circles ---
                    ui.separator();
                    ui.heading("Range Circles");
                    let mut circles_enabled = node.range_circles.is_some();
                    if ui
                        .checkbox(&mut circles_enabled, "Show range circles")
                        .on_hover_text(
                            "Draw concentric distance circles on the map for this node.",
                        )
                        .changed()
                    {
                        if circles_enabled {
                            node.range_circles =
                                Some(crate::graph::models::RangeCirclesConfig::default());
                        } else {
                            node.range_circles = None;
                        }
                    }

                    if let Some(ref mut cfg) = node.range_circles {
                        crate::app::units::distance_slider(
                            ui,
                            self.unit_system,
                            &mut cfg.spacing_m,
                            100.0..=50_000.0,
                            "Spacing",
                            "Distance between each concentric circle.",
                        );
                        crate::app::units::distance_slider(
                            ui,
                            self.unit_system,
                            &mut cfg.max_distance_m,
                            100.0..=200_000.0,
                            "Max Distance",
                            "Radius of the outermost range circle.",
                        );

                        ui.horizontal(|ui| {
                            ui.label("Distance Labels")
                                .on_hover_text("Choose what distance units to display on range circles in the viewport.");
                            let combo = egui::ComboBox::from_id_salt("node_range_circle_labels")
                                .selected_text(cfg.distance_labels.label())
                                .show_ui(ui, |ui| {
                                    for option in crate::graph::models::RangeCircleDistanceLabels::ALL {
                                        ui.selectable_value(
                                            &mut cfg.distance_labels,
                                            option,
                                            option.label(),
                                        )
                                        .on_hover_text(option.description());
                                    }
                                });
                            combo
                                .response
                                .on_hover_text(cfg.distance_labels.description());

                            if cfg.distance_labels != crate::graph::models::RangeCircleDistanceLabels::None {
                                ui.add(
                                    crate::app::ui::slider(&mut cfg.text_size, 8.0..=32.0)
                                        .step_by(1.0)
                                        .text("Text Size"),
                                )
                                .on_hover_text("Font size in points for viewport distance readouts.");
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.add(
                                crate::app::ui::slider(&mut cfg.line_width, 0.5..=10.0)
                                    .step_by(0.5)
                                    .text("Line Weight"),
                            )
                            .on_hover_text("Stroke width of the range circle lines in pixels.");

                            ui.add(
                                crate::app::ui::slider(&mut cfg.outline_width, 0.0..=10.0)
                                    .step_by(0.5)
                                    .text("Outline Weight"),
                            )
                            .on_hover_text("Stroke width of the contrasting outline in pixels. Set to 0 to disable.");
                        });

                        ui.horizontal(|ui| {
                            let mut hsva = egui::ecolor::Hsva::from_srgba_unmultiplied(cfg.color);
                            if ui
                                .color_edit_button_hsva(&mut hsva)
                                .on_hover_text("Color for the range circles (including opacity).")
                                .changed()
                            {
                                cfg.color = hsva.to_srgba_unmultiplied();
                            }
                            ui.label("Circle Color");

                            let mut outline_hsva =
                                egui::ecolor::Hsva::from_srgba_unmultiplied(cfg.outline_color);
                            if ui
                                .color_edit_button_hsva(&mut outline_hsva)
                                .on_hover_text("Outline color for the range circles (including opacity).")
                                .changed()
                            {
                                cfg.outline_color = outline_hsva.to_srgba_unmultiplied();
                            }
                            ui.label("Outline Color");
                        });
                    }
                }

                ui.separator();
                if ui
                    .button("Remove Node")
                    .on_hover_text("Permanently delete this node and all of its links.")
                    .clicked()
                {
                    to_remove = true;
                }
            }));
                    window_rect = shown.map(|r| r.response.rect);

                    if inline_create_group && !to_remove {
                        let draft = self.node_editor_new_group_draft.trim().to_string();
                        let color = self
                            .new_group_color_enabled
                            .then_some(self.new_group_color_draft);
                        self.mesh.update_node(orig_id, node.clone());
                        if self.create_node_group(&draft, color, &[orig_id]).is_some() {
                            self.node_editor_new_group_draft.clear();
                        }
                        node = self
                            .mesh
                            .get_node(orig_id)
                            .cloned()
                            .unwrap_or_else(|| node.clone());
                        last_synced = node.clone();
                    }

                    if !to_remove
                        && let Some(system_id) = builtin_selection
                        && let Some(before) = self.mesh.get_node(orig_id).cloned()
                    {
                        // Picking a built-in system copies it into the network; record the catalog change
                        // and the node edit as one compound command so a single undo reverts both.
                        self.flush_system_selection_edits();
                        if let Some(systems) = self.materialize_system_command(&system_id) {
                            self.mesh.update_node(orig_id, node.clone());
                            self.push_command(NetworkCommand::Compound(vec![
                                systems,
                                NetworkCommand::NodeEdited {
                                    before,
                                    after: node.clone(),
                                },
                            ]));
                            self.save_network();
                            self.trigger_recalculation(ui.ctx(), Some(orig_id));
                            self.trigger_coverage_for_selection(ui.ctx(), false);
                            last_synced = node.clone();
                        }
                    }

                    if to_remove {
                        // Whatever this session had already typed into the node is its
                        // own entry, so undoing the removal brings the node back as the
                        // editor left it and a second undo takes it back to how the
                        // session found it.
                        if let Some((_, before)) = self.node_edit_baseline.take()
                            && let Some(after) = self.mesh.get_node(orig_id).cloned()
                            && after != before
                        {
                            self.push_command(NetworkCommand::NodeEdited { before, after });
                        }
                        if let Some(removed_node) = self.mesh.get_node(orig_id).cloned() {
                            let links_to_remove: Vec<_> = self
                                .mesh
                                .links()
                                .filter(|l| l.source_id == orig_id || l.target_id == orig_id)
                                .cloned()
                                .collect();
                            self.mesh.remove_node(orig_id);
                            self.push_command(NetworkCommand::NodeRemoved {
                                node: removed_node,
                                links: links_to_remove,
                            });
                            self.save_network();
                        }
                        if self.selected_nodes.contains(&orig_id) {
                            self.selected_nodes.remove(&orig_id);
                        }
                    } else if is_open {
                        let record_attributes = attribute_edit_finished
                            && self
                                .node_edit_baseline
                                .as_ref()
                                .is_some_and(|(_, before)| before.attributes != node.attributes);
                        if node != last_synced {
                            // The user changed something in this window; push it to the mesh.
                            self.mesh.update_node(orig_id, node.clone());
                            self.save_network();

                            if node.rf_properties_changed(&last_synced) {
                                self.trigger_recalculation(ui.ctx(), Some(orig_id));
                                self.trigger_coverage_for_selection(ui.ctx(), false);
                            }

                            last_synced = node.clone();
                        }
                        self.editing_node = Some((orig_id, node, last_synced));
                        if record_attributes {
                            self.flush_open_node_edit();
                        }
                    } else if self.mesh.get_node(orig_id).is_some() {
                        // The window drew one more time before the close took effect,
                        // so write what that last frame captured. The undo entry for
                        // the whole session is recorded when the baseline settles,
                        // which measures against the profile the editor opened on
                        // rather than against these live write-throughs.
                        self.mesh.update_node(orig_id, node);
                    }
                }
                self.settle_node_edit(ui.ctx());
                self.clipboard_tasks.sync_editor(
                    self.network_document.epoch,
                    self.editing_node.as_ref().map(|(id, ..)| *id),
                );
                window_rect
            },
        )
    }

    /// Editor for a multi-node selection.
    ///
    /// Every row is gated by its own "Apply" checkbox, which is the difference
    /// between "set all of them to this" and "leave this alone". Nothing is
    /// written to the mesh until the user presses Apply, and the whole batch
    /// lands as a single [`NetworkCommand::MultipleNodesEdited`].
    pub fn show_bulk_edit_nodes_window(&mut self, ui: &mut egui::Ui) -> Option<egui::Rect> {
        if !self.can_edit_shared_nodes() {
            self.bulk_editing_nodes = None;
            return None;
        }
        let edit_catalog = self.can_edit_shared_catalog();
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::BulkNodeEditor),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let mut state = self.bulk_editing_nodes.take()?;

                // The selection can shrink underneath us (undo, a delete elsewhere);
                // drop any node that no longer exists rather than editing a ghost.
                state.ids.retain(|id| self.mesh.get_node(*id).is_some());
                if state.ids.len() < 2 {
                    return None;
                }

                let mut is_open = true;
                let mut apply_clicked = false;
                let mut cancel_clicked = false;
                let count = state.ids.len();

                let feet_first = self.unit_system.prefers_feet();
                let sorted_systems: Vec<(String, String)> = {
                    self.mesh
                        .available_systems()
                        .into_iter()
                        .filter(|sys| edit_catalog || self.mesh.get_system(&sys.id).is_some())
                        .map(|s| (s.id.clone(), s.short_string_with(feet_first)))
                        .collect()
                };
                let system_label = |id: &str| -> String {
                    sorted_systems
                        .iter()
                        .find(|(sys_id, _)| sys_id == id)
                        .map(|(_, label)| label.clone())
                        .unwrap_or_else(|| id.to_string())
                };

                let shown = window_layout::fit_to_contents(
            egui::Window::new(format!("Edit {} nodes", count))
            .id(egui::Id::new("bulk_edit_nodes"))
            .open(&mut is_open)
            .default_width(460.0)
            .min_width(400.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "Editing {} nodes. Only the rows you tick are written; \
                         everything else is left as it is on each node.",
                        count
                    ));
                    let guide_button = ui.button("Guide").on_hover_text(
                        "Open the Node Editor Companion Guide. It explains radio parameters, antenna overrides, and bulk editing.",
                    );
                    if guide_button.clicked() {
                        self.node_guide.reopen(Some(guide_button.id));
                    }
                });
                ui.weak(if advanced {
                    "Name, shortname and position are per-node and are not \
                     offered here."
                } else {
                    "Name and position are per-node and are not \
                     offered here."
                });
                ui.separator();

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.enabled.apply, "Apply")
                        .on_hover_text("Include the Enabled change when you apply this bulk edit.");
                    ui.add_enabled_ui(state.enabled.apply, |ui| {
                        ui.checkbox(&mut state.enabled.value, "Enabled")
                            .on_hover_text("Set whether selected nodes take part in link and coverage calculations.");
                    });
                    if state.enabled.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.hidden.apply, "Apply")
                        .on_hover_text("Include the Hidden change when you apply this bulk edit.");
                    ui.add_enabled_ui(state.hidden.apply, |ui| {
                        ui.checkbox(&mut state.hidden.value, "Hidden")
                            .on_hover_text("Hide the selected nodes on the map and exclude them from coverage. Enabled nodes can still appear in network analysis.");
                    });
                    if state.hidden.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.node_type.apply, "Apply")
                        .on_hover_text("Include the node role when you apply this bulk edit.");
                    ui.add_enabled_ui(state.node_type.apply, |ui| {
                        ui.label("Node Role:");
                        egui::ComboBox::from_id_salt("bulk_node_type_combo")
                            .selected_text(state.node_type.value.label())
                            .show_ui(ui, |ui| {
                                for role in crate::graph::models::NodeType::ALL {
                                    ui.selectable_value(
                                        &mut state.node_type.value,
                                        role.clone(),
                                        role.label(),
                                    );
                                }
                            })
                            .response
                            .on_hover_text("Select role (e.g. Repeater, User) to apply to all selected nodes.");
                    });
                    if state.node_type.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.system_id.apply, "Apply")
                        .on_hover_text("Include the radio system when you apply this bulk edit.");
                    ui.add_enabled_ui(state.system_id.apply, |ui| {
                        ui.label("System Profile:");
                        egui::ComboBox::from_id_salt("bulk_node_system_combo")
                            .selected_text(system_label(&state.system_id.value))
                            .show_ui(ui, |ui| {
                                for (id, label) in &sorted_systems {
                                    ui.selectable_value(
                                        &mut state.system_id.value,
                                        id.clone(),
                                        label,
                                    ).on_hover_text(format!(
                                        "Assign this profile to all selected nodes when Apply is pressed. ID: {id}. Built-ins become editable network copies when needed."
                                    ));
                                }
                            })
                            .response
                            .on_hover_text("Select radio system profile to apply to all selected nodes.");
                    });
                    if state.system_id.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.separator();

                bulk_override_row(
                    ui,
                    &mut state.tx_power_dbm,
                    "TX Power (dBm)",
                    0.0..=50.0,
                    1.0,
                    "Transmitter output power in decibels relative to one milliwatt (dBm).",
                );
                if advanced {
                    bulk_override_row(
                        ui,
                        &mut state.rx_sensitivity_dbm,
                        "RX Sensitivity (dBm)",
                        -120.0..=0.0,
                        1.0,
                        "Minimum received signal power in dBm required for successful reception.",
                    );
                }
                bulk_override_row(
                    ui,
                    &mut state.antenna_gain_dbi,
                    "Antenna Gain (dBi)",
                    0.0..=30.0,
                    1.0,
                    "Peak antenna gain in isotropic decibels (dBi).",
                );
                bulk_height_override_row(ui, &mut state.antenna_height_agl, self.unit_system);
                if advanced {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.antenna_height_reference.apply, "Apply")
                        .on_hover_text("Include the height reference when you apply this bulk edit.");
                    ui.add_enabled_ui(state.antenna_height_reference.apply, |ui| {
                        ui.label("Height Measured From:");
                        let label = match state.antenna_height_reference.value {
                            None => "Inherit system",
                            Some(reference) => reference.label(),
                        };
                        egui::ComboBox::from_id_salt("bulk_height_reference_combo")
                            .selected_text(label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.antenna_height_reference.value,
                                    None,
                                    "Inherit system",
                                );
                                for option in crate::graph::models::HeightReference::ALL {
                                    ui.selectable_value(
                                        &mut state.antenna_height_reference.value,
                                        Some(option),
                                        option.label(),
                                    )
                                    .on_hover_text(option.description());
                                }
                            })
                            .response
                            .on_hover_text("Choose whether heights are measured from bare ground or the LiDAR surface, or inherit the radio system's reference.");
                    });
                });
                bulk_override_row(
                    ui,
                    &mut state.system_loss_db,
                    "System Loss (dB)",
                    0.0..=20.0,
                    0.5,
                    "Feedline, connector, and insertion losses between transmitter and antenna in decibels.",
                );

                ui.separator();

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.antenna_directional.apply, "Apply")
                        .on_hover_text("Include the antenna pattern when you apply this bulk edit.");
                    ui.add_enabled_ui(state.antenna_directional.apply, |ui| {
                        ui.label("Antenna Pattern:");
                        let label = match state.antenna_directional.value {
                            None => "Inherit system",
                            Some(false) => "Omnidirectional",
                            Some(true) => "Directional",
                        };
                        egui::ComboBox::from_id_salt("bulk_antenna_pattern_combo")
                            .selected_text(label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.antenna_directional.value,
                                    None,
                                    "Inherit system",
                                );
                                ui.selectable_value(
                                    &mut state.antenna_directional.value,
                                    Some(false),
                                    "Omnidirectional",
                                );
                                ui.selectable_value(
                                    &mut state.antenna_directional.value,
                                    Some(true),
                                    "Directional",
                                );
                            })
                            .response
                            .on_hover_text("Directional or omnidirectional pattern to apply to selected nodes.");
                    })
                    .response
                    .on_hover_text(DIRECTIONAL_TOOLTIP);
                    if state.antenna_directional.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                bulk_override_row(
                    ui,
                    &mut state.antenna_azimuth_deg,
                    "Antenna Azimuth (deg)",
                    0.0..=359.0,
                    1.0,
                    "Compass bearing (0–359°) that the directional antenna is pointed toward.",
                );
                bulk_override_row(
                    ui,
                    &mut state.antenna_front_to_back_db,
                    "Front-to-Back (dB)",
                    0.0..=40.0,
                    1.0,
                    "Ratio of front-lobe to back-lobe gain in dB for directional antennas.",
                );

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.antenna_elevation_deg.apply, "Apply")
                        .on_hover_text("Include antenna tilt when you apply this bulk edit.");
                    ui.add_enabled_ui(state.antenna_elevation_deg.apply, |ui| {
                        ui.add(
                            crate::app::ui::slider(
                                &mut state.antenna_elevation_deg.value,
                                -90.0..=90.0,
                            )
                            .step_by(1.0)
                            .text("Antenna Tilt (deg)"),
                        )
                        .on_hover_text(TILT_TOOLTIP);
                    });
                    if state.antenna_elevation_deg.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.separator();

                bulk_distance_override_row(ui, &mut state.coverage_range_km, self.unit_system);

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.coverage_resolution_m.apply, "Apply")
                        .on_hover_text("Include coverage resolution when you apply this bulk edit.");
                    ui.add_enabled_ui(state.coverage_resolution_m.apply, |ui| {
                        crate::app::units::height_slider(
                            ui,
                            self.unit_system,
                            &mut state.coverage_resolution_m.value,
                            10.0..=500.0,
                            "Coverage Resolution",
                            5.0,
                            "Size of each evaluated hex cell for coverage on selected nodes.",
                        );
                    });
                    if state.coverage_resolution_m.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.coverage_angular_resolution_deg.apply, "Apply")
                        .on_hover_text("Include angular resolution when you apply this bulk edit.");
                    ui.add_enabled_ui(state.coverage_angular_resolution_deg.apply, |ui| {
                        ui.add(
                            crate::app::ui::slider(
                                &mut state.coverage_angular_resolution_deg.value,
                                0.1..=5.0,
                            )
                            .step_by(0.1)
                            .text("Angular Resolution (deg)"),
                        )
                        .on_hover_text("Angular step between radial rays for Radial Sweep coverage mode. Has no effect in Vertex Grid mode.");
                    });
                    if state.coverage_angular_resolution_deg.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                ui.separator();

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.range_circles.apply, "Apply")
                        .on_hover_text(
                            "Include range circles when you apply this bulk edit.",
                        );
                    ui.add_enabled_ui(state.range_circles.apply, |ui| {
                        let mut enabled = state.range_circles.value.is_some();
                        if ui
                            .checkbox(&mut enabled, "Range Circles")
                            .on_hover_text(
                                "Enable or disable concentric range circles for selected nodes.",
                            )
                            .changed()
                        {
                            if enabled {
                                state.range_circles.value = Some(
                                    crate::graph::models::RangeCirclesConfig::default(),
                                );
                            } else {
                                state.range_circles.value = None;
                            }
                        }
                    });
                    if state.range_circles.mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });

                if let (true, Some(cfg)) =
                    (state.range_circles.apply, &mut state.range_circles.value)
                {
                    ui.indent("bulk_range_circles_indent", |ui| {
                        crate::app::units::distance_slider(
                            ui,
                            self.unit_system,
                            &mut cfg.spacing_m,
                            100.0..=50_000.0,
                            "Spacing",
                            "Distance between each concentric circle.",
                        );

                        crate::app::units::distance_slider(
                            ui,
                            self.unit_system,
                            &mut cfg.max_distance_m,
                            100.0..=200_000.0,
                            "Max Distance",
                            "Radius of the outermost range circle.",
                        );

                        ui.horizontal(|ui| {
                            ui.label("Distance Labels")
                                .on_hover_text("Choose what distance units to display on range circles in the viewport.");
                            let combo = egui::ComboBox::from_id_salt("bulk_range_circle_labels")
                                .selected_text(cfg.distance_labels.label())
                                .show_ui(ui, |ui| {
                                    for option in crate::graph::models::RangeCircleDistanceLabels::ALL {
                                        ui.selectable_value(
                                            &mut cfg.distance_labels,
                                            option,
                                            option.label(),
                                        )
                                        .on_hover_text(option.description());
                                    }
                                });
                            combo
                                .response
                                .on_hover_text(cfg.distance_labels.description());

                            if cfg.distance_labels != crate::graph::models::RangeCircleDistanceLabels::None {
                                ui.add(
                                    crate::app::ui::slider(&mut cfg.text_size, 8.0..=32.0)
                                        .step_by(1.0)
                                        .text("Text Size"),
                                )
                                .on_hover_text("Font size in points for viewport distance readouts.");
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.add(
                                crate::app::ui::slider(&mut cfg.line_width, 0.5..=10.0)
                                    .step_by(0.5)
                                    .text("Line Weight"),
                            )
                            .on_hover_text("Stroke width of the range circle lines in pixels.");

                            ui.add(
                                crate::app::ui::slider(&mut cfg.outline_width, 0.0..=10.0)
                                    .step_by(0.5)
                                    .text("Outline Weight"),
                            )
                            .on_hover_text("Stroke width of the contrasting outline in pixels. Set to 0 to disable.");
                        });

                        ui.horizontal(|ui| {
                            let mut hsva =
                                egui::ecolor::Hsva::from_srgba_unmultiplied(cfg.color);
                            if ui
                                .color_edit_button_hsva(&mut hsva)
                                .on_hover_text(
                                    "Color for the range circles (including opacity).",
                                )
                                .changed()
                            {
                                cfg.color = hsva.to_srgba_unmultiplied();
                            }
                            ui.label("Circle Color");

                            let mut outline_hsva =
                                egui::ecolor::Hsva::from_srgba_unmultiplied(
                                    cfg.outline_color,
                                );
                            if ui
                                .color_edit_button_hsva(&mut outline_hsva)
                                .on_hover_text(
                                    "Outline color for the range circles (including opacity).",
                                )
                                .changed()
                            {
                                cfg.outline_color = outline_hsva.to_srgba_unmultiplied();
                            }
                            ui.label("Outline Color");
                        });
                    });
                }
                }

                ui.separator();
                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.groups_apply, "Apply")
                        .on_hover_text("Include group changes when you apply this bulk edit.");
                    ui.add_enabled_ui(state.groups_apply, |ui| {
                        ui.label("Node Groups:");
                        egui::ComboBox::from_id_salt("bulk_node_groups_mode_combo")
                            .selected_text(state.groups_mode.label())
                            .show_ui(ui, |ui| {
                                for mode in BulkGroupMode::ALL {
                                    ui.selectable_value(&mut state.groups_mode, mode, mode.label())
                                        .on_hover_text(mode.description());
                                }
                            })
                            .response
                            .on_hover_text(state.groups_mode.description());
                    });
                    if state.groups_mixed {
                        ui.weak(MIXED_VALUE_HINT);
                    }
                });
                if state.groups_apply {
                    let available_groups = self.mesh.available_groups();
                    ui.indent("bulk_groups_indent", |ui| {
                        node_groups::picker(
                            ui,
                            &available_groups,
                            &mut state.group_filter,
                            |ui, group| {
                                let mut checked = state.groups_selected.contains(&group.id);
                                if node_groups::checkbox(ui, &mut checked, group)
                                    .on_hover_text(format!(
                                        "Include \"{}\" in this bulk group operation.",
                                        group.name
                                    ))
                                    .changed()
                                {
                                    if checked {
                                        state.groups_selected.push(group.id.clone());
                                    } else {
                                        state.groups_selected.retain(|id| id != &group.id);
                                    }
                                }
                                true
                            },
                        );
                        ui.horizontal_wrapped(|ui| {
                            if !edit_catalog {
                                ui.weak("Choose existing groups.").on_hover_text(PUBLISHER_ONLY_CATALOG);
                                return;
                            }
                            if state.groups_mode != BulkGroupMode::RemoveFromGroups {
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.new_group_name)
                                        .desired_width(170.0)
                                        .hint_text("New group (; for multiple)"),
                                )
                                .on_hover_text("Stage new groups to create when applying the bulk edit.");
                            }
                            if ui
                                .button("Manage Groups…")
                                .on_hover_text("Open the Node Groups Manager window.")
                                .clicked()
                            {
                                self.show_node_groups_window = true;
                            }
                        });
                    });
                }

                ui.separator();
                let hidden_changes = !advanced && state.has_advanced_changes();
                if hidden_changes {
                    ui.label("This draft includes Advanced fields. Switch the bulk editor to Advanced to review them before applying.");
                }
                ui.horizontal(|ui| {
                    let armed = state.has_changes();
                    if ui
                        .add_enabled(
                            armed && !hidden_changes,
                            egui::Button::new(format!("Apply to {} nodes", count)),
                        )
                        .on_hover_text("Save the checked changes to every selected node.")
                        .on_disabled_hover_text(if hidden_changes {
                            "Review the armed Advanced fields before applying this draft."
                        } else {
                            "Check a field to include it in this edit."
                        })
                        .clicked()
                    {
                        apply_clicked = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Close without changing anything.")
                        .clicked()
                    {
                        cancel_clicked = true;
                    }
                    if !armed {
                        ui.weak("Tick a row to enable Apply.");
                    }
                });
            }));
                let window_rect = shown.map(|r| r.response.rect);

                if apply_clicked {
                    self.apply_bulk_node_edit(ui.ctx(), &state);
                    return window_rect;
                }
                if cancel_clicked || !is_open {
                    return window_rect;
                }
                self.bulk_editing_nodes = Some(state);
                window_rect
            },
        )
    }

    /// Renders the nonmodal Node Editor Companion Guide alongside the active node editor.
    pub(crate) fn show_node_guide(&mut self, ctx: &egui::Context, parent_rect: Option<egui::Rect>) {
        let node_editor_open = self.editing_node.is_some() || self.bulk_editing_nodes.is_some();
        self.node_guide
            .sync(node_editor_open, self.node_guide_auto_show);
        let bulk = self.bulk_editing_nodes.is_some();
        let surface = if bulk {
            crate::app::UiSurface::BulkNodeEditor
        } else {
            crate::app::UiSurface::NodeEditor
        };
        let guide = super::companion_guide::node_editor_guide(self.surface_level(surface), bulk);
        let guide_response =
            self.node_guide
                .show(ctx, parent_rect, guide, &mut self.node_guide_auto_show);
        if guide_response.auto_show_changed {
            self.save_map_settings();
        }
        if let Some(route) = guide_response.documentation_route {
            crate::app::file_commands::spawn_open_documentation(route);
        }
    }

    /// Carries out a node context-menu pick.
    ///
    /// The map's own menu intercepts `Duplicate` first so the copy lands beside
    /// the original on screen; everywhere else it is offset a short way east.
    pub(crate) fn handle_node_menu_request(
        &mut self,
        ctx: &egui::Context,
        request: NodeMenuRequest,
    ) {
        match request {
            NodeMenuRequest::Edit(ids) => self.open_node_editor(&ids),
            NodeMenuRequest::Duplicate(id) => {
                if let Some(source) = self.mesh.get_node(id).cloned() {
                    let (lat, lon) = (source.lat, source.lon + 0.01);
                    self.duplicate_node(ctx, &source, lat, lon);
                }
            }
            NodeMenuRequest::SetHidden(ids, hidden) => self.set_nodes_hidden(&ids, hidden),
            NodeMenuRequest::SetEnabled(ids, enabled) => self.set_nodes_enabled(ctx, &ids, enabled),
            NodeMenuRequest::ToggleGroup(ids, group_id) => {
                self.toggle_nodes_in_group(&ids, &group_id);
            }
            NodeMenuRequest::RemoveFromAllGroups(ids) => {
                self.clear_nodes_groups(&ids);
            }
            NodeMenuRequest::OpenGroupsManager => {
                if self.can_edit_shared_catalog() {
                    self.show_node_groups_window = true;
                }
            }
            NodeMenuRequest::Delete(ids) => self.request_node_removal(&ids),
            NodeMenuRequest::ShowIndependentPaths(a, b) => {
                // The menu lists the pair by ID; the selection order decides the source.
                let pair = super::super::independent_paths::selected_pair(
                    &self.selected_node_recency,
                    &std::collections::HashSet::from([a, b]),
                )
                .unwrap_or((a, b));
                self.independent_paths.pin(pair.0, pair.1);
            }
        }
    }

    /// Opens the single-node editor for one id, or the bulk editor for several.
    pub(crate) fn open_node_editor(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        if ids.len() > 1 {
            let profiles: Vec<NodeProfile> = ids
                .iter()
                .filter_map(|id| self.mesh.get_node(*id).cloned())
                .collect();
            if profiles.len() > 1 {
                self.bulk_editing_nodes =
                    Some(BulkNodeEdit::new(&profiles, self.coverage_range_m / 1000.0));
            }
        } else if let Some(id) = ids.first()
            && let Some(node) = self.mesh.get_node(*id).cloned()
        {
            self.editing_node = Some((*id, node.clone(), node));
        }
    }

    /// Adds a copy of `source` at the given position as its own undo entry.
    pub(crate) fn duplicate_node(
        &mut self,
        ctx: &egui::Context,
        source: &NodeProfile,
        lat: f64,
        lon: f64,
    ) {
        let Some(new_id) = self.allocate_node_id_for_edit() else {
            return;
        };
        let mut new_node = source.clone();
        new_node.id = new_id;
        if !new_node.name.ends_with("(Copy)") {
            new_node.name = format!("{} (Copy)", new_node.name);
        }
        new_node.lat = lat;
        new_node.lon = lon;
        self.mesh.add_node(new_node.clone());
        self.push_command(NetworkCommand::NodeAdded(new_node));
        self.save_network();
        self.trigger_recalculation(ctx, Some(new_id));
    }

    /// Deletes one node outright, or raises the bulk confirmation for several.
    ///
    /// The confirmation acts on the current selection, which every node menu
    /// has already retargeted onto the nodes it named.
    pub(crate) fn request_node_removal(&mut self, ids: &[crate::graph::models::NodeId]) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        if ids.len() > 1 {
            self.show_delete_nodes_confirm =
                Some(crate::app::menu_commands::PendingNodeDeletion::new(
                    self.network_document.epoch,
                    ids,
                ));
            return;
        }
        let Some(id) = ids.first() else {
            return;
        };
        if let Some(removed_node) = self.mesh.get_node(*id).cloned() {
            let links_to_remove: Vec<_> = self
                .mesh
                .links()
                .filter(|l| l.source_id == *id || l.target_id == *id)
                .cloned()
                .collect();
            self.mesh.remove_node(*id);
            self.push_command(NetworkCommand::NodeRemoved {
                node: removed_node,
                links: links_to_remove,
            });
        }
        self.selected_nodes.remove(id);
        self.forget_missing_nodes();
        self.save_network();
    }

    /// Applies a bulk edit to the mesh as one undoable command.
    pub(crate) fn apply_bulk_node_edit(&mut self, ctx: &egui::Context, state: &BulkNodeEdit) {
        if !self.can_edit_shared_nodes() {
            return;
        }
        if !self.can_edit_shared_catalog()
            && ((state.groups_apply
                && state.groups_mode != BulkGroupMode::RemoveFromGroups
                && !state.new_group_name.trim().is_empty())
                || (state.system_id.apply
                    && self.mesh.get_system(&state.system_id.value).is_none()))
        {
            self.error_dialog = Some(PUBLISHER_ONLY_CATALOG.into());
            return;
        }
        self.flush_system_selection_edits();
        self.commit_groups_edit();
        let before_groups = self.mesh.groups.clone();
        let mut resolved_state = state.clone();
        resolved_state
            .groups_selected
            .retain(|id| self.mesh.get_group(id).is_some());
        if resolved_state.groups_apply
            && resolved_state.groups_mode != BulkGroupMode::RemoveFromGroups
        {
            for part in resolved_state.new_group_name.split(';') {
                let color = self.mesh.next_default_group_color();
                if let Some(id) = self.mesh.ensure_group_by_display_name(part, Some(color))
                    && !resolved_state.groups_selected.contains(&id)
                {
                    resolved_state.groups_selected.push(id);
                }
            }
        }
        let groups_changed = self.mesh.groups != before_groups;
        if groups_changed {
            self.new_group_color_draft = self.mesh.next_default_group_color();
        }

        let mut pairs: Vec<(NodeProfile, NodeProfile)> = Vec::new();
        for id in &resolved_state.ids {
            let Some(before) = self.mesh.get_node(*id).cloned() else {
                continue;
            };
            let mut after = before.clone();
            resolved_state.apply_to(&mut after);
            if after != before {
                pairs.push((before, after));
            }
        }
        let materialize = resolved_state.system_id.apply
            && self
                .mesh
                .get_system(&resolved_state.system_id.value)
                .is_none()
            && crate::graph::models::SystemProfile::builtin_by_id(&resolved_state.system_id.value)
                .is_some();
        if pairs.is_empty() && !materialize && !groups_changed {
            return;
        }
        let rf_changed = materialize
            || pairs
                .iter()
                .any(|(before, after)| before.rf_properties_changed(after));
        let mut commands = Vec::new();
        if groups_changed {
            commands.push(NetworkCommand::GroupsChanged {
                before: before_groups,
                after: self.mesh.groups.clone(),
            });
        }
        if materialize
            && let Some(command) = self.materialize_system_command(&resolved_state.system_id.value)
        {
            commands.push(command);
        }
        for (_, after) in &pairs {
            self.mesh.update_node(after.id, after.clone());
        }
        if !pairs.is_empty() {
            commands.push(NetworkCommand::MultipleNodesEdited(pairs));
        }
        self.push_command(if commands.len() == 1 {
            commands.pop().unwrap()
        } else {
            NetworkCommand::Compound(commands)
        });
        self.save_network();
        if rf_changed {
            self.trigger_recalculation(ctx, None);
            self.trigger_coverage_for_selection(ctx, false);
        }
    }

    pub fn show_evaluated_link_window(&mut self, ui: &mut egui::Ui) {
        self.show_link_profile_workbench(ui);
    }

    /// Terrain profile along the measured ruler path. Shows a spinner while the worker-sampled
    /// profile is pending; closing the window only hides it.
    pub fn show_ruler_profile_window(&mut self, ui: &mut egui::Ui) {
        if !self.ruler_profile_visible {
            return;
        }

        let mut is_open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Ruler Terrain Profile")
                .open(&mut is_open)
                .default_width(600.0)
                .resizable(true),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                crate::app::ui::tool_guides::button(
                    ui,
                    crate::app::ui::tool_guides::ToolGuide::Ruler,
                );
                if let Some(profile) = &self.ruler_profile {
                    let measured = profile.samples.iter().filter_map(|&(_, value)| value);
                    let missing = profile.samples.len() - measured.clone().count();
                    let (min_elevation_m, max_elevation_m) = measured.fold(
                        (f64::INFINITY, f64::NEG_INFINITY),
                        |(min, max), elevation_m| {
                            (min.min(elevation_m), max.max(elevation_m))
                        },
                    );
                    ui.label(format!(
                        "Path: {}",
                        crate::app::format_ruler_distance(
                            profile.total_distance_m,
                            self.unit_system
                        ),
                    ));
                    if min_elevation_m.is_finite() {
                        ui.label(format!("Sampled terrain: {}–{}", self.unit_system.height(min_elevation_m), self.unit_system.height(max_elevation_m)));
                    }
                    if missing > 0 {
                        ui.weak(format!("Terrain source unavailable for {missing} of {} samples. Gaps are shown in the profile.", profile.samples.len()));
                    }
                    // Capped the same way as the link profile: without this the
                    // chart's height follows the window's width and runs off the
                    // bottom of a wide window.
                    let plot_height = (ui.available_width() / 2.0).min(ui.available_height());
                    let plot = Plot::new("ruler_terrain_profile_plot")
                        .allow_zoom(true)
                        .allow_drag(true)
                        .view_aspect(2.0)
                        .x_axis_formatter({
                            let units = self.unit_system;
                            move |mark, _| units.distance(mark.value)
                        })
                        .y_axis_formatter({
                            let units = self.unit_system;
                            move |mark, _| units.stacked_elevation(mark.value)
                        })
                        .height(plot_height);
                    if min_elevation_m.is_finite() {
                        plot.show(ui, |plot_ui| {
                            for (index, chunk) in profile.samples.split(|(_, elevation)| elevation.is_none()).filter(|chunk| !chunk.is_empty()).enumerate() {
                                let points: PlotPoints = chunk.iter().filter_map(|(distance, elevation)| elevation.map(|z| [*distance, z])).collect();
                                plot_ui.line(Line::new("Terrain", points).id(egui::Id::new(("ruler_terrain_segment", index))).color(egui::Color32::from_rgb(139, 69, 19)));
                            }
                        });
                    }
                } else if self.ruler_profile_pending_revision.is_some() {
                    ui.spinner();
                    ui.label("Sampling terrain along the measured path...");
                } else {
                    ui.label("Add at least two ruler points to view a terrain profile.");
                }
            })
        });
        if !is_open {
            self.ruler_profile_visible = false;
        }
    }

    /// First-launch prompt for the display unit system. Closing it without choosing keeps the
    /// default and still records that the prompt was shown.
    pub(crate) fn show_unit_choice_dialog(&mut self, ui: &mut egui::Ui) {
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Choose display units")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label("Choose the units you want to use in RidgeCast.");
                ui.label("Both units will be shown, with your choice first.");
                ui.horizontal(|ui| {
                    for units in [
                        crate::app::units::UnitSystem::Metric,
                        crate::app::units::UnitSystem::UsCustomary,
                    ] {
                        if ui
                            .button(units.label())
                            .on_hover_text(format!(
                                "Use {} for distance and height controls.",
                                units.label()
                            ))
                            .clicked()
                        {
                            self.apply_unit_system(units);
                        }
                    }
                });
            })
        });
        if !open {
            self.show_first_launch_units = false;
            self.save_unit_system();
            self.save_interface_preferences();
        }
    }

    /// Notice shown once to existing users when the interface defaults to Basic mode.
    pub(crate) fn show_basic_mode_notice_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.show_basic_mode_notice {
            return;
        }
        let mut open = true;
        let mut switch_to_advanced = false;
        let mut continue_basic = false;
        window_layout::fit_to_contents(
            egui::Window::new("RidgeCast now starts in Basic mode")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(440.0)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.label(
                    "RidgeCast now starts in Basic mode to keep the workspace focused on placing sites, checking links, and mapping coverage.",
                );
                ui.add_space(4.0);
                ui.label(
                    "Your saved networks, settings, and RF calculation accuracy are unchanged. All advanced tools — Network Analysis, Site Finder, LiDAR surfaces, FCC Amateur Licenses, and detailed RF and geodata controls — remain available.",
                );
                ui.add_space(4.0);
                ui.label(
                    "Use the Basic | Advanced toggle at the top-right of the menu bar (or in Settings → Application Preferences) to switch at any time.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Continue in Basic mode")
                        .on_hover_text(
                            "Stay in Basic mode and dismiss this notice. You can switch to Advanced mode at any time from the menu bar.",
                        )
                        .clicked()
                    {
                        continue_basic = true;
                    }
                    if ui
                        .button("Switch to Advanced mode")
                        .on_hover_text(
                            "Switch immediately to Advanced mode with all menus, overlays, and detailed settings visible.",
                        )
                        .clicked()
                    {
                        switch_to_advanced = true;
                    }
                });
            });
        });
        if switch_to_advanced {
            self.set_interface_mode(crate::app::InterfaceMode::Advanced, ui.ctx());
        } else if continue_basic || !open {
            self.show_basic_mode_notice = false;
            self.save_interface_preferences();
        }
    }

    /// Application Preferences window: units, propagation model, and shortnames.
    ///
    /// A propagation change is applied process-wide, saved, and drops cached link evaluations;
    /// it triggers a full recalculation (and invalidates Site Finder rankings) only if the model
    /// or one of its inputs actually differs from before the frame.
    pub fn show_settings_window(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::Preferences),
            || {
                if self.show_settings_window {
                    let advanced =
                        super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                    let mut requested_interface_preferences = None;
                    let mut is_open = true;
                    window_layout::fit_to_contents(
                egui::Window::new("Application Preferences")
                .open(&mut is_open)
                .default_width(540.0)
                .min_width(440.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Preferences);
                    ui.heading("General Settings");

                    let mut mode = self.interface_preferences.mode;
                    egui::ComboBox::from_label("Interface mode")
                        .selected_text(mode.label())
                        .show_ui(ui, |ui| {
                            for choice in [crate::app::InterfaceMode::Basic, crate::app::InterfaceMode::Advanced, crate::app::InterfaceMode::Custom] {
                                ui.selectable_value(&mut mode, choice, choice.label())
                                    .on_hover_text(match choice {
                                        crate::app::InterfaceMode::Basic => "Show common planning controls.",
                                        crate::app::InterfaceMode::Advanced => "Show all planning, propagation, and analysis controls.",
                                        crate::app::InterfaceMode::Custom => "Choose Basic or Advanced for each window and panel.",
                                    });
                            }
                        }).response.on_hover_text("Choose how much detail RidgeCast shows.");
                    if mode != self.interface_preferences.mode {
                        let mut preferences = self.interface_preferences.clone();
                        preferences.set_mode(mode);
                        requested_interface_preferences = Some(preferences);
                    }
                    if mode == crate::app::InterfaceMode::Custom {
                        ui.collapsing("Window and panel levels", |ui| {
                            for surface in crate::app::UiSurface::ALL {
                                let mut level = requested_interface_preferences.as_ref().unwrap_or(&self.interface_preferences).level_for(surface);
                                let before = level;
                                egui::ComboBox::from_id_salt(surface)
                                    .selected_text(level.label())
                                    .show_ui(ui, |ui| {
                                        for choice in [crate::app::InterfaceLevel::Basic, crate::app::InterfaceLevel::Advanced] {
                                            ui.selectable_value(&mut level, choice, choice.label())
                                                .on_hover_text("Set how much detail this window or panel displays.");
                                        }
                                    })
                                    .response.on_hover_text(surface.label());
                                ui.label(surface.label());
                                if level != before {
                                    requested_interface_preferences.get_or_insert_with(|| self.interface_preferences.clone())
                                        .set_surface_override(surface, level);
                                }
                            }
                        });
                    }

                    let mut selected_units = self.unit_system;
                    egui::ComboBox::from_label("Distance and height units")
                        .selected_text(self.unit_system.label())
                        .show_ui(ui, |ui| {
                            for units in [
                                crate::app::units::UnitSystem::Metric,
                                crate::app::units::UnitSystem::UsCustomary,
                            ] {
                                ui.selectable_value(&mut selected_units, units, units.label())
                                    .on_hover_text(format!("Show {} values first, with the equivalent in parentheses.", units.label()));
                            }
                        })
                        .response
                        .on_hover_text("Choose the units used by distance and height controls throughout RidgeCast.");
                    if selected_units != self.unit_system {
                        self.apply_unit_system(selected_units);
                    }

                    if advanced {
                    if ui
                        .button("Open performance log folder")
                        .on_hover_text("Show the folder holding performance-log.jsonl, a record of how long link, coverage and Site Finder runs took and what each reused from caches.")
                        .clicked()
                        && let Some(folder) = crate::perf_log::log_path().parent()
                        && let Err(error) = super::open_path::open_file_async(ui.ctx(), folder)
                    {
                        self.error_dialog = Some(error);
                    }

                    ui.separator();
                    ui.heading("Propagation");
                    ui.label(
                        "This application-wide selection is used by network links, coverage, \
                         Site Finder, previews, amateur links, and link diagnostics.",
                    );
                    use crate::engine::propagation::PropagationModel;
                    let previous_propagation = self.propagation_settings.clone();
                    let draft_changed = crate::app::ui::rf_settings::p1812_settings_ui(ui, &mut self.p1812_draft, self.unit_system);
                    let mut draft_readiness = self.p1812_draft.as_ref().map_or_else(
                        || Err("Configure DN, N0, and a radio-climatic zone.".to_owned()),
                        |draft| draft.validate(),
                    );
                    if self.p1812_recovery
                        || (self.propagation_settings.model == PropagationModel::ItuRP1812Complete
                            && draft_readiness.is_err())
                    {
                        if let Err(reason) = &draft_readiness {
                            ui.colored_label(egui::Color32::YELLOW, reason);
                        }
                        if self.p1812_recovery {
                            ui.small("Saved Complete P.1812 assumptions need attention. Select Complete P.1812 again after supplying the required inputs.");
                        } else {
                            ui.small("Calculations are using the last applied Complete P.1812 assumptions.");
                            if ui.button("Restore applied assumptions").on_hover_text("Replace the draft with the assumptions currently used by calculations.").clicked() {
                                self.p1812_draft = self.propagation_settings.p1812_complete.clone();
                                draft_readiness = self.propagation_settings.complete_p1812_readiness();
                            }
                        }
                    }
                    let mut propagation_changed = false;
                    let mut selected_model = self.propagation_settings.model;
                    egui::ComboBox::from_label("Propagation model")
                        .selected_text(self.propagation_settings.model.label())
                        .show_ui(ui, |ui| {
                            for model in PropagationModel::ALL {
                                ui.add_enabled_ui(model != PropagationModel::ItuRP1812Complete || draft_readiness.is_ok(), |ui| {
                                ui
                                    .selectable_value(
                                        &mut selected_model,
                                        model,
                                        model.label(),
                                    )
                                    .on_hover_text(model.description());
                                });
                            }
                        }).response.on_hover_text("Select the propagation backend. Complete outdoor P.1812 requires explicit validated inputs above.");
                    if selected_model != self.propagation_settings.model {
                        self.propagation_settings.model = selected_model;
                        self.p1812_recovery = false;
                        propagation_changed = true;
                    }
                    if (draft_changed || propagation_changed)
                        && (draft_readiness.is_ok() || selected_model != PropagationModel::ItuRP1812Complete)
                    {
                        self.propagation_settings.p1812_complete = self.p1812_draft.clone();
                        propagation_changed = true;
                    }

                    if self.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItuRP1812
                    {
                        ui.horizontal(|ui| {
                            ui.label("Time percentage").on_hover_text(
                                "The terrain-diffraction approximation evaluates only a fixed \
                                 median path. ITU-R P.1812 time-variability mechanisms are not implemented.",
                            );
                            ui.label("50% (median)");
                        });
                    }

                    if self.propagation_settings.model
                        == crate::engine::propagation::PropagationModel::ItmLongleyRice
                    {
                        propagation_changed |= crate::app::ui::rf_settings::itm_settings_ui(
                            ui,
                            &mut self.propagation_settings.itm,
                        );

                    }

                    if propagation_changed {
                        self.commit_propagation_settings(ui.ctx(), &previous_propagation);
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("Ambient Noise:").on_hover_text(
                            "Environmental noise floors, unlicensed in-band traffic seeds, receiver desensitization, \
                             and population density weighting are configured per network.",
                        );
                        if ui
                            .button("Configure Ambient Noise…")
                            .on_hover_text(
                                "Open the Ambient Noise Settings window to fine-tune environmental noise floor modeling, \
                                 unlicensed ISM/SRD band congestion, receiver front-end desensitization, and urban density blending.",
                            )
                            .clicked()
                        {
                            self.show_ambient_noise_window = true;
                        }
                    });

                    ui.separator();
                    let shortname_before = self.shortname.clone();
                    ui.add(crate::app::ui::slider(&mut self.shortname.max_len, 2..=20).text("Target Shortname Length"))
                        .on_hover_text("Set a target length in characters for generated shortnames. Names can stay longer if the chosen fallback can't shorten them enough. Shortnames you typed are kept.");
                    egui::ComboBox::from_label("Shortname Fallback")
                        .selected_text(match self.shortname.fallback {
                            crate::shortname::FallbackMode::Off => "None (show longer name)",
                            crate::shortname::FallbackMode::Prefix => "Clip Word Endings",
                            crate::shortname::FallbackMode::InternalVowelsThenPrefix => {
                                "Drop Vowels, Then Clip"
                            }
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::Off,
                                "None (show longer name)",
                            )
                            .on_hover_text(
                                "Only approved abbreviations are used. A name they cannot shorten \
                                 enough is shown longer than the target.",
                            );
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::Prefix,
                                "Clip Word Endings",
                            )
                            .on_hover_text(
                                "Then trims letters off the end of the longest ordinary word, \
                                 one at a time, never below three letters. Experimental.",
                            );
                            ui.selectable_value(
                                &mut self.shortname.fallback,
                                crate::shortname::FallbackMode::InternalVowelsThenPrefix,
                                "Drop Vowels, Then Clip",
                            )
                            .on_hover_text(
                                "Then removes inner vowels from the longest ordinary word before \
                                 clipping its end, never below three letters. Experimental.",
                            );
                        })
                        .response
                        .on_hover_text(
                            "What to do when approved abbreviations cannot shorten a name to the \
                             target. Numbers, call signs, abbreviations and directions are never \
                             shortened this way.",
                        );
                    let regions = crate::graph::models::shortname_alias_regions();
                    let region_name = |code: &Option<String>| match code {
                        None => "None".to_string(),
                        Some(code) => regions
                            .iter()
                            .find(|(c, _)| c == code)
                            .map_or_else(|| code.clone(), |(_, name)| name.clone()),
                    };
                    egui::ComboBox::from_label("Shortname Region")
                        .selected_text(region_name(&self.shortname.region))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.shortname.region, None, "None")
                                .on_hover_text("Use no place aliases.");
                            for (code, name) in &regions {
                                ui.selectable_value(
                                    &mut self.shortname.region,
                                    Some(code.clone()),
                                    name,
                                )
                                .on_hover_text(format!(
                                    "Use reviewed place aliases for {name}."
                                ));
                            }
                        })
                        .response
                        .on_hover_text(
                            "Enables reviewed local place aliases for one region, such as \
                             Olympia → Oly in Washington or Portland → PDX in Oregon. Aliases never \
                             apply outside their region.",
                        );
                    if self.shortname != shortname_before {
                        self.save_map_settings();
                    }
                    }
                }));
                    if let Some(preferences) = requested_interface_preferences {
                        self.apply_interface_preferences(preferences, ui.ctx());
                    }
                    if !is_open {
                        self.show_settings_window = false;
                    }
                }
            },
        );
    }

    /// Terrain & Geodata Settings: cache root, terrain sources and mirror failover order,
    /// memory budget, and the geodata disk-cache limits.
    ///
    /// Source tests are polled every frame even while the window is closed so results for
    /// removed sources are pruned. Cache scans, eviction and compaction run on the cache
    /// maintenance thread; this window only requests them.
    pub fn show_terrain_settings_window(&mut self, ui: &mut egui::Ui) {
        self.source_tests.poll();
        let config = self.terrain_manager.config();
        let mut sources: Vec<_> =
            config
                .us3dep_s3_mirrors
                .iter()
                .map(|endpoint| ProbeSource::Terrain(endpoint.clone(), TerrainProbeKind::Us3dep10m))
                .chain(config.glo30_mirrors.iter().map(|endpoint| {
                    ProbeSource::Terrain(endpoint.clone(), TerrainProbeKind::Glo30)
                }))
                .chain(
                    self.population_manager
                        .sources()
                        .into_iter()
                        .map(ProbeSource::Population),
                )
                .collect();
        sources.push(ProbeSource::Dynamic3dep);
        self.source_tests.retain_sources(&sources);
        if self.show_terrain_settings_window {
            let mut is_open = true;
            window_layout::fit_to_contents(
                egui::Window::new("Terrain & Geodata Settings")
                .open(&mut is_open)
                .default_width(640.0)
                .min_width(520.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Terrain);
                    ui.label(egui::RichText::new("Application Cache Directory:").strong());
                    let cache_pending = self.cache_directory_pending();
                    let folder_dialog = egui::Id::new("settings-cache-folder");
                    ui.add_enabled_ui(!cache_pending, |ui| ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.custom_cache_dir)
                            .on_hover_text("Custom cache path for elevation data and tile caches (leave empty for default OS cache directory).");
                        if ui
                            .add_enabled(
                                !super::file_dialog::is_pending(ui.ctx(), folder_dialog),
                                egui::Button::new("Browse..."),
                            )
                            .on_hover_text("Select a folder to use as the cache directory")
                            .clicked()
                        {
                            super::file_dialog::request(ui.ctx(), folder_dialog, || {
                                rfd::FileDialog::new().pick_folder()
                            });
                        }
                        if let Some(Some(path)) = super::file_dialog::take(ui.ctx(), folder_dialog) {
                            self.custom_cache_dir = path.to_string_lossy().into_owned();
                        }
                    }));
                    ui.label("Active cache root:");
                    ui.monospace(self.active_cache_root.display().to_string());
                    ui.small("An empty field uses the default cache folder. Switching folders cancels active downloads.");
                    let local_sources_ready = self.local_data.ready_for_cache_change();
                    if ui.add_enabled(
                        !cache_pending && local_sources_ready && !super::file_dialog::is_pending(ui.ctx(), folder_dialog),
                        egui::Button::new("Apply Cache Folder"),
                    )
                    .on_hover_text("Prepare the selected folder and registered local sources, then switch caches and save the preference.")
                    .on_disabled_hover_text(if cache_pending {
                        "This cache folder is still being applied."
                    } else if !local_sources_ready {
                        "Wait for the current local source operation to finish."
                    } else {
                        "Finish choosing a folder first."
                    })
                    .clicked()
                    {
                        self.prepare_cache_directory();
                    }
                    if self.cache_directory_pending() {
                        let target = (!self.custom_cache_dir.trim().is_empty())
                            .then(|| std::path::Path::new(self.custom_cache_dir.trim()));
                        let target = crate::app::config::CacheLayout::resolve(target);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("Applying {}", target.root.display()));
                        });
                    }
                    if let Some(error) = self.settings_save_state.errors.get(&crate::app::SettingsSaveKind::CacheDirectory) {
                        ui.colored_label(egui::Color32::YELLOW, error);
                    }
                ui.separator();
                ui.heading("Terrain & Mapping");
                ui.label(egui::RichText::new("Map Overlay Behavior:").strong());
                let mut map_settings_changed = false;
                if ui.checkbox(&mut self.show_terrain_status_overlay, "Show Tile Status on Map")
                    .on_hover_text("Outline known terrain tiles on the map: green = loaded, amber = downloading, red = failed, gray = no data available")
                    .changed()
                {
                    map_settings_changed = true;
                }
                if ui.checkbox(&mut self.prefetch_coverage_terrain, "Prefetch Tiles Near Nodes")
                    .on_hover_text("Automatically download terrain tiles within coverage range of every node, so link and coverage calculations don't wait on downloads")
                    .changed()
                {
                    map_settings_changed = true;
                }
                if map_settings_changed {
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }

                ui.add_space(4.0);
                ui.label(egui::RichText::new("Terrain Data Sources:").strong());
                let mut config = self.terrain_manager.config();
                let mut config_changed = false;
                let dep_res = config.three_dep_target_resolution_m.round() as i32;
                if ui.checkbox(&mut config.enable_3dep, format!("{}m - USGS 3DEP (dynamic, US)", dep_res)).on_hover_text("High resolution USGS 3DEP dynamic data inside the US. Resolution is set by the slider below.").clicked() {
                    config_changed = true;
                }
                if ui.checkbox(&mut config.enable_3dep_s3_mirror, "10m - USGS 3DEP S3 (US)").on_hover_text("Static 10m USGS tiles on AWS S3: bulk coverage and backup for the dynamic 3DEP service").clicked() {
                    config_changed = true;
                }
                if ui.checkbox(&mut config.enable_glo30, "30m - Copernicus GLO-30 (Global)").on_hover_text("Global 30m resolution Copernicus DEM data").clicked() {
                    config_changed = true;
                }
                if ui.checkbox(&mut config.enable_legacy_skadi_fallback, "30m - Legacy SRTM (fallback)").on_hover_text("Legacy Mapzen/Skadi 30-90m SRTM fallback").clicked() {
                    config_changed = true;
                }

                if ui.checkbox(
                    &mut config.ask_to_enable_missing_terrain,
                    crate::app::ui::coverage_terrain::PROMPT_CONTROL,
                ).on_hover_text(
                    "After rendering available coverage, ask whether to enable a disabled terrain dataset to fill missing elevations. Disabling this keeps partial coverage without prompts; it does not enable datasets or downloads.",
                ).changed() {
                    config_changed = true;
                }

                if config.enable_3dep {
                    let mut res = config.three_dep_target_resolution_m;
                    if crate::app::units::height_slider(
                        ui,
                        self.unit_system,
                        &mut res,
                        1.0..=30.0,
                        "3DEP Target Res",
                        1.0,
                        "Ground resolution for dynamic 3DEP tiles. Tile size is derived automatically to stay within the service's reliable download limits.",
                    )
                    .changed()
                    {
                        config.three_dep_target_resolution_m = res;
                        config_changed = true;
                    }
                }

                ui.separator();
                ui.heading("Mirror Preferences");
                ui.label(
                    "Each enabled endpoint is tried in order when the preceding endpoint fails. RidgeCast validates the downloaded GeoTIFF before caching it.",
                );
                ui.small("Test checks only the selected source, bypasses cached files, and stops after the first valid sample. Hover a failure for details.");
                egui::CollapsingHeader::new("USGS 3DEP dynamic service")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.label("The dynamic source uses USGS's elevation service rather than static mirrors. A 3 m target requests output spacing; native resolution varies by location.");
                        ui.horizontal(|ui| {
                            self.source_tests.button(ui, ProbeSource::Dynamic3dep);
                            ui.label("USGS 3DEP elevation service");
                        });
                        self.source_tests.status(ui, &ProbeSource::Dynamic3dep);
                    })
                    .header_response
                    .on_hover_text("Show or hide the USGS 3DEP dynamic service details and source test.");
                egui::CollapsingHeader::new("USGS 3DEP 10m mirrors")
                    .default_open(false)
                    .show(ui, |ui| {
                        if ordered_mirror_endpoint_list(
                            ui,
                            "us3dep_s3_mirrors",
                            &mut config.us3dep_s3_mirrors,
                            "Schema: each template must produce one 1 x 1 degree GeoTIFF and include {tile}, such as n48w123.",
                            &mut self.source_tests,
                            TerrainProbeKind::Us3dep10m,
                        ) {
                            config_changed = true;
                        }
                    });
                egui::CollapsingHeader::new("Copernicus GLO-30 mirrors")
                    .default_open(false)
                    .show(ui, |ui| {
                        if ordered_mirror_endpoint_list(
                            ui,
                            "glo30_mirrors",
                            &mut config.glo30_mirrors,
                            "Schema: each template must produce the GLO-30 GeoTIFF. Use {cog} for Copernicus_DSM_COG_10_... names or {cop30} for hosts that omit COG_.",
                            &mut self.source_tests,
                            TerrainProbeKind::Glo30,
                        ) {
                            config_changed = true;
                        }
                    });
                ui.separator();
                let previous_propagation = crate::engine::propagation::settings();
                if self.lidar_settings_ui(ui) {
                    self.commit_propagation_settings(ui.ctx(), &previous_propagation);
                }
                ui.separator();
                egui::CollapsingHeader::new("WorldPop population sources")
                    .default_open(false)
                    .show(ui, |ui| {
                        let mut population_sources = self.population_manager.sources();
                        if ordered_population_source_list(ui, &mut population_sources, &mut self.source_tests) {
                            self.population_manager.update_sources(population_sources);
                            self.save_population_sources();
                        }
                    });

                ui.separator();
                ui.heading("Memory & Disk Budgets");
                ui.label(egui::RichText::new("Decoded Tile Memory:").strong());
                let mut automatic = config.automatic_tile_cache();
                let mode_changed = ui.horizontal(|ui| {
                    let auto_changed = ui.selectable_value(&mut automatic, true, "Automatic")
                        .on_hover_text("Share up to 20% of physical RAM across decoded terrain and prepared surfaces. Available memory can lower the allowance; idle tiles are trimmed in the background.")
                        .changed();
                    let manual_changed = ui.selectable_value(&mut automatic, false, "Manual")
                        .on_hover_text("Use the saved per-source retention budget. Recently accessed terrain tiles may exceed it to prevent repeated decoding.")
                        .changed();
                    auto_changed || manual_changed
                }).inner;
                if mode_changed {
                    config.tile_cache_auto = Some(automatic);
                    config_changed = true;
                }
                if automatic {
                    let memory = crate::engine::decoded_memory::snapshot();
                    let gib = 1024.0 * 1024.0 * 1024.0;
                    ui.label(format!("Combined cache allowance: {:.1} GiB · retained: {:.1} GiB",
                        memory.target_bytes as f64 / gib, memory.resident_bytes as f64 / gib));
                    if memory.total_bytes > 0 {
                        ui.label(format!("Physical RAM: {:.1} GiB · available: {:.1} GiB",
                            memory.total_bytes as f64 / gib, memory.available_bytes as f64 / gib));
                    } else {
                        ui.label("Memory reading unavailable; using a conservative 512 MiB allowance.");
                    }
                    ui.label("Recently accessed terrain and pinned working sets may exceed the allowance.");
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs(5));
                } else {
                    let mut budget_mb = config.tile_cache_budget_mb;
                    if ui
                        .add(
                            crate::app::ui::slider(
                                &mut budget_mb,
                                512..=crate::engine::terrain::MAX_TILE_CACHE_BUDGET_MB,
                            )
                            .logarithmic(true)
                            .suffix(" MB")
                            .text("Per-source tile cache"),
                        )
                        .on_hover_text(format!(
                            "How much decoded terrain to keep in RAM, per elevation source. \
                             This is a retention cap, not an upfront allocation.\n\n\
                             One 1° 3DEP S3 tile is ~{} MB decoded, so a wide coverage range can \
                             span several GB. Tiles in active use are always kept even when that \
                             exceeds this cap, so raising it mainly avoids re-decoding areas \
                             you pan away from and come back to.",
                            crate::engine::terrain::us3dep_s3::NOMINAL_TILE_DECODED_BYTES / 1_000_000
                        ))
                        .changed()
                    {
                        config.tile_cache_budget_mb = budget_mb;
                        config.tile_cache_auto = Some(false);
                        config_changed = true;
                    }
                    ui.label(format!(
                        "Currently holding {:.1} GB of decoded tiles across all sources.",
                        self.terrain_manager.tile_cache_bytes() as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }

                if config_changed {
                    self.terrain_manager.update_config(config);
                    self.save_terrain_config();
                    if let Some(ref mut srtm) = self.map_manager.srtm_tiles {
                        srtm.clear_cache();
                    }
                }

                ui.separator();
                ui.label(egui::RichText::new("Geodata Disk Cache:").strong());
                ui.label(
                    "Caps for downloaded map tiles, terrain, and land cover. When a cap is \
                     exceeded, the least recently used files are deleted in the background \
                     until the cache fits again. Data still in use is never removed.",
                );

                use crate::engine::disk_cache;
                let cache_usage = disk_cache::usage();
                let cache_busy = disk_cache::is_busy();
                let budgets_loading = self.cache_budget_state.loading;
                let repairing_budgets = self.cache_budget_state.warning.is_some();
                let budgets_saving = self
                    .settings_save_state
                    .pending
                    .contains(&crate::app::SettingsSaveKind::CacheBudgets);
                // A successful repair adopts its saved snapshot. Keep a new
                // unfinished draft from being overwritten by that reply.
                let budgets_editable = !(budgets_loading || repairing_budgets && budgets_saving);
                if budgets_loading {
                    ui.label("Loading saved cache limits…");
                }
                if let Some(warning) = &self.cache_budget_state.warning {
                    ui.colored_label(ui.visuals().warn_fg_color, warning);
                    if ui
                        .add_enabled(!budgets_saving, egui::Button::new("Save current budgets"))
                        .on_hover_text(
                            "Replace the unreadable cache-budget configuration with the limits \
                             shown below. Enforcement resumes only after saving succeeds.",
                        )
                        .clicked()
                    {
                        self.save_cache_budgets(
                            self.cache_budget_state
                                .repair_budgets
                                .unwrap_or_else(disk_cache::budgets),
                        );
                    }
                }
                let mut budgets = self
                    .cache_budget_state
                    .repair_budgets
                    .unwrap_or_else(disk_cache::budgets);
                let mut budgets_changed = false;
                // Only a settled value is persisted and enforced: evicting on
                // every frame of a drag would delete data while the user is
                // still dialing the cap in.
                let mut budgets_committed = false;

                // Shared by the per-category rows and the overall row.
                let limit_widget = |ui: &mut egui::Ui, limit_mb: &mut u64| -> egui::Response {
                    let mut gigabytes = *limit_mb as f64 / 1024.0;
                    let response = ui.add_enabled(
                        budgets_editable,
                        crate::app::ui::drag_value(&mut gigabytes)
                            .range(
                                disk_cache::MIN_LIMIT_MB as f64 / 1024.0
                                    ..=disk_cache::MAX_LIMIT_MB as f64 / 1024.0,
                            )
                            .speed(0.25)
                            .max_decimals(2)
                            .suffix(" GB"),
                    )
                    .on_hover_text("Maximum disk storage allocated for this cache category before least-recently-used files are evicted.");
                    if response.changed() {
                        *limit_mb = (gigabytes * 1024.0).round() as u64;
                    }
                    response
                };
                let used_label = |usage_bytes: Option<u64>| match usage_bytes {
                    Some(bytes) => disk_cache::format_bytes(bytes),
                    None => "measuring…".to_string(),
                };

                egui::Grid::new("geodata_cache_grid")
                    .num_columns(3)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("");
                        ui.label(egui::RichText::new("Used").strong());
                        ui.label(egui::RichText::new("Limit").strong());
                        ui.end_row();

                        for category in disk_cache::CacheCategory::ALL {
                            ui.label(category.label())
                                .on_hover_text(category.description());
                            ui.monospace(used_label(
                                cache_usage.map(|usage| usage.of(category).bytes),
                            ));
                            ui.horizontal(|ui| {
                                let mut limited =
                                    budgets.category_limit_mb(category).is_some();
                                if ui
                                    .add_enabled(
                                        budgets_editable,
                                        egui::Checkbox::new(&mut limited, ""),
                                    )
                                    .on_hover_text("Cap this category on its own")
                                    .changed()
                                {
                                    budgets.set_category_limit_mb(
                                        category,
                                        limited.then(|| {
                                            disk_cache::suggested_limit_mb(category)
                                        }),
                                    );
                                    budgets_changed = true;
                                    budgets_committed = true;
                                }
                                match budgets.category_limit_mb(category) {
                                    Some(mut limit_mb) => {
                                        let response = limit_widget(ui, &mut limit_mb);
                                        if response.changed() {
                                            budgets.set_category_limit_mb(
                                                category,
                                                Some(limit_mb),
                                            );
                                            budgets_changed = true;
                                        }
                                        if response.drag_stopped() || response.lost_focus() {
                                            budgets_committed = true;
                                        }
                                    }
                                    None => {
                                        ui.weak("No limit");
                                    }
                                }
                            });
                            ui.end_row();
                        }

                        if let Some(unclaimed) =
                            cache_usage.map(|usage| usage.unclaimed).filter(|u| u.files > 0)
                        {
                            ui.label("Other data").on_hover_text(
                                "Files in the cache folder that belong to no category, such as \
                                 the amateur license database. Measured so this total matches \
                                 the folder on disk, but never deleted automatically.",
                            );
                            ui.monospace(disk_cache::format_bytes(unclaimed.bytes));
                            ui.weak("Never evicted");
                            ui.end_row();
                        }

                        ui.label(egui::RichText::new("Total").strong());
                        let total_used = ui.monospace(used_label(cache_usage.map(|usage| {
                            usage.total_bytes() + usage.unclaimed.bytes
                        })));
                        if let Some(usage) = cache_usage {
                            total_used.on_hover_text(format!(
                                "{} cached files",
                                usage.total_files()
                            ));
                        }
                        // There is deliberately no overall cap: eviction is per category, so
                        // one cache can never evict another category's data.
                        ui.weak("Sum of the caps above").on_hover_text(
                            "Caps apply per category only, so filling one cache never evicts \
                             data from another.",
                        );
                        ui.end_row();
                    });

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!cache_busy, egui::Button::new("Refresh"))
                        .on_hover_text("Re-measure the cache on disk")
                        .clicked()
                    {
                        disk_cache::request_scan();
                    }
                    if ui
                        .add_enabled(
                            !cache_busy && !budgets_loading && !repairing_budgets,
                            egui::Button::new("Evict now"),
                        )
                        .on_hover_text("Remove older cache files to meet the limits above. Removed data may need downloading or recalculation.")
                        .clicked()
                    {
                        disk_cache::request_eviction();
                    }
                    if ui
                        .add_enabled(!cache_busy, egui::Button::new("Compact"))
                        .on_hover_text(
                            "Rewrite cached elevation tiles compressed, in the background. \
                             Deletes nothing and typically reclaims about two thirds of the \
                             terrain cache. Newly downloaded tiles are already compressed.",
                        )
                        .clicked()
                    {
                        disk_cache::request_compaction();
                    }
                    ui.menu_button("Clear cache…", |ui| {
                        if ui
                            .button("Everything")
                            .on_hover_text(
                                "Clear every cache category listed here. Saved networks are kept. Reusing the data may require downloads or recalculation.",
                            )
                            .clicked()
                        {
                            disk_cache::request_clear(None);
                            ui.close();
                        }
                        for category in disk_cache::CacheCategory::ALL {
                            if ui
                                .button(category.label())
                                .on_hover_text(category.description())
                                .clicked()
                            {
                                disk_cache::request_clear(Some(category));
                                ui.close();
                            }
                        }
                    });
                    if cache_busy {
                        ui.spinner();
                    }
                });
                if let Some(report) = disk_cache::last_report() {
                    ui.weak(report);
                }

                // Without a cap nothing is ever swept, and the cache grows for
                // as long as the application is used. One real cache reached
                // 42 GB this way while this window sat here looking healthy.
                if !budgets.any_limit() {
                    let size = cache_usage
                        .map(|usage| {
                            format!(
                                " It currently holds {}.",
                                disk_cache::format_bytes(
                                    usage.total_bytes() + usage.unclaimed.bytes
                                )
                            )
                        })
                        .unwrap_or_default();
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!(
                            "⚠ No limit is set, so nothing is ever deleted and this cache \
                             will grow without bound.{size}"
                        ),
                    )
                    .on_hover_text(
                        "Tick a limit above to have the least recently used files swept \
                         automatically.",
                    );
                }

                if budgets_changed {
                    if repairing_budgets {
                        self.cache_budget_state.repair_budgets = Some(budgets);
                    } else {
                        disk_cache::set_budgets(budgets);
                    }
                }
                if budgets_committed {
                    self.save_cache_budgets(budgets);
                    if !repairing_budgets {
                        disk_cache::request_eviction();
                    }
                }

                // Measuring walks the whole cache, so it always happens on
                // the maintenance thread; this only asks for a refresh when
                // the readout is missing or stale.
                let usage_age_secs = cache_usage.map(|usage| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        .saturating_sub(usage.measured_at_secs)
                });
                if !cache_busy && usage_age_secs.is_none_or(|age| age >= 30) {
                    disk_cache::request_scan();
                }
                if cache_busy {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(500));
                }

                }));
            if !is_open {
                self.show_terrain_settings_window = false;
            }
        }
    }

    /// Switches the app onto a cache layout that a worker already prepared on disk: cancels
    /// in-flight downloads, swaps in the prepared terrain, land-cover and population
    /// managers, rebuilds the map and coverage caches, and starts a coverage refresh.
    pub(crate) fn apply_cache_layout(
        &mut self,
        ctx: &egui::Context,
        prepared: crate::app::PreparedCacheLayout,
    ) {
        crate::engine::download_tracker::cancel_all();
        let cache_layout = prepared.layout;
        cache_layout.activate_with_budgets(crate::engine::disk_cache::budgets());

        let old_memory = self.map_manager.memory.clone();
        let base_map = self.map_manager.base_map;
        self.map_manager = crate::map::tiles::MapManager::new_prepared(
            ctx.clone(),
            Some(cache_layout.map_tiles.clone()),
            base_map,
        );
        self.map_manager.memory = old_memory;

        // Preferences may have changed while the worker prepared the cache.
        prepared
            .terrain_manager
            .update_config(self.terrain_manager.config());
        self.terrain_manager = prepared.terrain_manager;
        self.terrain_manager.activate_runtime_config();
        self.water_vector = std::sync::Arc::new(crate::map::water_vector::WaterVectorService::new(
            cache_layout.root.clone(),
            ctx.clone(),
        ));
        self.map_manager.srtm_tiles = Some(
            crate::map::srtm::SrtmTiles::new(self.terrain_manager.clone(), ctx.clone())
                .with_land_cover(prepared.land_cover_manager.clone())
                .with_water(self.water_vector.clone()),
        );

        let land_cover_manager = prepared.land_cover_manager;
        land_cover_manager.preload_cached_tiles();
        self.land_cover_manager = land_cover_manager.clone();
        self.map_manager.land_cover_tiles = Some(crate::map::landcover::LandCoverTiles::new(
            land_cover_manager,
            ctx.clone(),
        ));

        prepared
            .population_manager
            .update_sources(self.population_manager.sources());
        self.population_manager = prepared.population_manager;
        self.population_manager.preload_cached_tiles();

        self.amateur.rebind_cache(&cache_layout.root);
        self.amateur.start_bundled_import_if_needed(ctx);
        self.coverage_cache_mgr = std::sync::Arc::new(std::sync::Mutex::new(
            crate::engine::coverage_cache::CoverageCache::new(&cache_layout.root),
        ));
        self.active_cache_root = cache_layout.root;
        self.invalidate_link_profile_sources();
        self.trigger_coverage_for_selection(ctx, false);
    }
    /// Radio Systems Manager. Edits write straight through to the mesh; `systems_edit_baseline`
    /// is the table the window opened with, and one undo entry is recorded when a gesture
    /// settles (or immediately for add/copy/delete). Live RF edits invalidate analysis at once.
    pub fn show_systems_manager(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.show_systems_manager = false;
            self.systems_edit_baseline = None;
            return;
        }
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::SystemsManager),
            || {
                let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let feet_first = self.unit_system.prefers_feet();
                if self.show_systems_manager {
                    let ctx = ui.ctx().clone();
                    let mut is_open = true;
                    // This window writes straight through to the mesh, so the table it
                    // started from is what its undo entry is measured against.
                    if self.systems_edit_baseline.is_none() {
                        self.systems_edit_baseline = Some(self.mesh.systems.clone());
                    }
                    // Set by the buttons that add, copy or delete a system: those are
                    // discrete actions rather than a gesture, so they are recorded the
                    // moment they happen instead of waiting for the fields to settle.
                    let mut structural_change = false;
                    // Live RF inputs must invalidate analysis before a drag/text edit
                    // settles into one history entry. Read-only widget access is neutral.
                    let mut live_field_change = false;
                    // Collected before the loop takes a mutable borrow of the systems map.
                    let azimuth_targets = self.azimuth_target_choices(None, ui.ctx());
                    window_layout::fit_to_contents(
                egui::Window::new("Radio Systems Manager")
                .open(&mut is_open)
                .default_width(520.0)
                .min_width(420.0),
                &ctx,
            )
                .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Systems);
                    let mut to_remove = None;
                    let mut to_duplicate: Option<crate::graph::models::SystemProfile> = None;
                    let assigned_systems: std::collections::HashSet<_> = if self.is_online_network() {
                        self.mesh.nodes().filter_map(|node| node.system_id.clone()).collect()
                    } else {
                        Default::default()
                    };

                    let mut sorted_sys_ids: Vec<_> = self.mesh.systems.keys().cloned().collect();
                    sorted_sys_ids.sort();

                    for id in sorted_sys_ids {
                        let sys = self.mesh.systems_mut().get_mut(&id).unwrap();
                        let id_salt = ui.make_persistent_id(&sys.id);
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            id_salt,
                            false,
                        )
                        .show_header(ui, |ui| {
                            ui.strong(sys.short_string_with(feet_first));
                        })
                        .body(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("Name:");
                                live_field_change |= ui.text_edit_singleline(&mut sys.name)
                                    .on_hover_text("Descriptive name for this radio system profile.")
                                    .changed();
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("System Loss (dB)");
                                    live_field_change |= ui.add(crate::app::ui::drag_value(&mut sys.system_loss_db).speed(0.1))
                                        .on_hover_text("Feedline, connector, and insertion losses between transmitter and antenna in decibels.")
                                        .changed();
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.label("TX Power:");
                                live_field_change |= ui.add(crate::app::ui::drag_value(&mut sys.tx_power_dbm).speed(0.1))
                                    .on_hover_text("Transmitter output power in decibels relative to one milliwatt (dBm).")
                                    .changed();
                                ui.label("dBm");
                                let w = 10.0_f64.powf((sys.tx_power_dbm - 30.0) / 10.0);
                                if w < 1.0 {
                                    ui.label(format!("({:.0} mW)", w * 1000.0));
                                } else {
                                    ui.label(format!("({:.1} W)", w));
                                }
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("RX Sensitivity (dBm)");
                                    live_field_change |= ui.add(
                                        crate::app::ui::drag_value(&mut sys.rx_sensitivity_dbm).speed(0.1),
                                    )
                                    .on_hover_text("Minimum received signal power in dBm required for successful reception.")
                                    .changed();
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.label("Antenna Gain (dBi)");
                                live_field_change |= ui.add(crate::app::ui::drag_value(&mut sys.antenna_gain_dbi).speed(0.1))
                                    .on_hover_text("Peak antenna gain in isotropic decibels (dBi).")
                                    .changed();
                            });
                            if advanced {
                                let directional_changed = ui
                                    .checkbox(&mut sys.antenna_directional, "Directional antenna")
                                    .on_hover_text(DIRECTIONAL_TOOLTIP)
                                    .changed();
                                live_field_change |= directional_changed;
                                if directional_changed && !sys.antenna_directional {
                                    sys.antenna_azimuth_target_id = None;
                                }
                                if sys.antenna_directional {
                                    ui.indent(&id, |ui| {
                                        // A system is shared by many nodes, so a
                                        // target lock has no single bearing to show.
                                        live_field_change |= directional_antenna_ui(
                                            ui,
                                            &id,
                                            &mut sys.antenna_azimuth_deg,
                                            &mut sys.antenna_azimuth_target_id,
                                            &mut sys.antenna_front_to_back_db,
                                            azimuth_targets.as_deref().map(Vec::as_slice),
                                            None,
                                        );
                                    });
                                }
                            }
                            ui.horizontal(|ui| {
                                ui.label(if advanced {
                                    format!(
                                        "Antenna Height {}:",
                                        sys.antenna_height_reference.suffix()
                                    )
                                } else {
                                    "Antenna Height:".to_string()
                                });
                                live_field_change |= crate::app::units::height_slider(
                                    ui,
                                    self.unit_system,
                                    &mut sys.antenna_height_agl,
                                    0.1..=1_000.0,
                                    "Antenna Height",
                                    1.0,
                                    "Default antenna height for this system.",
                                ).changed();
                            });
                            if advanced {
                                ui.horizontal(|ui| {
                                    ui.label("Measured from:").on_hover_text(
                                        crate::graph::models::HeightReference::Surface.description(),
                                    );
                                    egui::ComboBox::from_id_salt(format!("sys_height_reference_{id}"))
                                        .selected_text(sys.antenna_height_reference.label())
                                        .show_ui(ui, |ui| {
                                            for option in crate::graph::models::HeightReference::ALL {
                                                live_field_change |= ui.selectable_value(
                                                    &mut sys.antenna_height_reference,
                                                    option,
                                                    option.label(),
                                                )
                                                .on_hover_text(option.description())
                                                .changed();
                                            }
                                        });
                                });

                                ui.push_id(("system_rf_response", &id, self.network_document.epoch), |ui| {
                                    live_field_change |= crate::app::ui::rf_settings::antenna_response_ui(
                                        ui,
                                        &mut sys.antenna_vertical_response,
                                        &mut sys.antenna_pattern,
                                    );
                                });
                            }
                            ui.horizontal(|ui| {
                                let assigned_online = assigned_systems.contains(&id);
                                if ui
                                    .add_enabled(!assigned_online, egui::Button::new("Delete System"))
                                    .on_hover_text("Remove this radio system from the network. On local networks, sites still using it fall back to their default settings.")
                                    .on_disabled_hover_text("Reassign the sites using this radio system before deleting it from the shared network.")
                                    .clicked()
                                {
                                    to_remove = Some(id.clone());
                                }
                                if ui
                                    .button("Duplicate System")
                                    .on_hover_text(
                                        "Adds an unused copy; no nodes are reassigned to it.",
                                    )
                                    .clicked()
                                {
                                    to_duplicate = Some(sys.clone());
                                }
                            });
                        });
                    }

                    ui.separator();
                    ui.menu_button("Add Built-in System…", |ui| {
                        for template in crate::graph::models::SystemProfile::builtin_catalog() {
                            let present = self.mesh.get_system(&template.id).is_some();
                            if ui.add_enabled(!present, egui::Button::new(template.short_string_with(feet_first)))
                                .on_hover_text(if present {
                                    "This built-in already has an editable network copy. Existing values are preserved."
                                } else {
                                    "Add an editable copy of this built-in profile to the network. This can be undone."
                                })
                                .clicked()
                            {
                                structural_change |= self.mesh.materialize_builtin_system(&template.id) == Some(true);
                                ui.close();
                            }
                        }
                    }).response.on_hover_text("Add a built-in radio profile, including Pocket Node, without replacing an existing profile.");
                    if ui
                        .button("Add New System")
                        .on_hover_text("Create a new system profile with default parameters.")
                        .clicked()
                    {
                        let new_id = self.mesh.unused_system_id();
                        let new_sys = crate::graph::models::SystemProfile {
                            id: new_id,
                            ..Default::default()
                        };
                        self.mesh.add_system(new_sys);
                        structural_change = true;
                    }

                    if let Some(source) = to_duplicate {
                        let new_id = self.mesh.unused_system_id();
                        let base_name = if source.name.is_empty() {
                            source.id.clone()
                        } else {
                            source.name.clone()
                        };
                        self.mesh.add_system(crate::graph::models::SystemProfile {
                            id: new_id,
                            name: format!("{} (copy)", base_name),
                            ..source
                        });
                        structural_change = true;
                    }

                    if let Some(id) = to_remove {
                        self.mesh.systems_mut().remove(&id);
                        structural_change = true;
                    }
                }));

                    if live_field_change || structural_change {
                        self.mesh.mark_systems_changed();
                        self.save_network();
                    }

                    // Field edits write through on every frame of a drag, so recording
                    // them only once the pointer is free and no text field has focus is
                    // what makes one gesture one undo entry -- and keeps a drag from
                    // starting a whole-network solve per frame.
                    let settled = !ctx.egui_is_using_pointer() && !ctx.text_edit_focused();
                    if structural_change || settled || !is_open {
                        self.flush_open_node_edit();
                        if self.commit_systems_edit() {
                            self.save_network();
                            self.trigger_recalculation(&ctx, None);
                            self.trigger_coverage_for_selection(&ctx, false);
                        }
                    }
                    if !is_open {
                        self.show_systems_manager = false;
                        self.systems_edit_baseline = None;
                    }
                }
            },
        );
    }

    /// Node Groups Manager. Lets users create, rename, color, filter, batch-toggle, and delete groups.
    pub fn show_node_groups_manager(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_catalog() {
            self.show_node_groups_window = false;
            self.groups_edit_baseline = None;
            return;
        }
        if !self.show_node_groups_window {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut is_open = true;
        if self.groups_edit_baseline.is_none() {
            self.groups_edit_baseline = Some(self.mesh.groups.clone());
        }

        enum ManagerAction {
            Create { assign_selected: bool },
            Delete(String),
            Select(Vec<crate::graph::models::NodeId>, bool),
            AddSelected(String),
            RemoveSelected(String),
            SetEnabled(Vec<crate::graph::models::NodeId>, bool),
            SetHidden(Vec<crate::graph::models::NodeId>, bool),
            Filter(String),
        }

        struct GroupRowInfo {
            id: String,
            member_ids: Vec<crate::graph::models::NodeId>,
            enabled_count: usize,
            visible_count: usize,
        }

        let mut members = std::collections::HashMap::<&str, Vec<_>>::new();
        for node in self.mesh.nodes() {
            for id in &node.groups {
                members.entry(id.as_str()).or_default().push(node);
            }
        }
        let rows: Vec<GroupRowInfo> = self
            .mesh
            .available_groups()
            .into_iter()
            .map(|group| {
                let nodes = members.remove(group.id.as_str()).unwrap_or_default();
                GroupRowInfo {
                    id: group.id,
                    member_ids: nodes.iter().map(|node| node.id).collect(),
                    enabled_count: nodes.iter().filter(|node| node.enabled).count(),
                    visible_count: nodes.iter().filter(|node| !node.hidden).count(),
                }
            })
            .collect();

        let mut live_field_change = false;
        let mut action: Option<ManagerAction> = None;
        let selected_count = self.selected_nodes.len();

        window_layout::fit_to_contents(
            egui::Window::new("Node Groups Manager")
                .open(&mut is_open)
                .default_width(640.0)
                .min_width(480.0),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.strong("Create Group");
                ui.horizontal_wrapped(|ui| {
                    let draft_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.new_group_name_draft)
                                .desired_width(200.0)
                                .hint_text("New group name…"),
                        )
                        .on_hover_text("Enter a display name for the new node group.");

                    ui.checkbox(&mut self.new_group_color_enabled, "Color")
                        .on_hover_text("Attach an optional badge color to this group for list and map markers.");
                    if self.new_group_color_enabled {
                        let mut color = egui::Color32::from_rgba_unmultiplied(
                            self.new_group_color_draft[0],
                            self.new_group_color_draft[1],
                            self.new_group_color_draft[2],
                            self.new_group_color_draft[3],
                        );
                        if ui
                            .color_edit_button_srgba(&mut color)
                            .on_hover_text("Pick the badge color for this new group.")
                            .changed()
                        {
                            self.new_group_color_draft = color.to_srgba_unmultiplied();
                        }
                    }
                    let has_name = !self.new_group_name_draft.trim().is_empty();
                    if has_name
                        && draft_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: false,
                        });
                    }
                    if ui
                        .add_enabled(has_name, egui::Button::new("Create Group"))
                        .on_hover_text("Create the node group.")
                        .on_disabled_hover_text("Enter a group name first.")
                        .clicked()
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: false,
                        });
                    }
                    if selected_count > 0
                        && ui
                            .add_enabled(
                                has_name,
                                egui::Button::new(format!("Create & Assign ({selected_count})")),
                            )
                            .on_hover_text("Create the node group and immediately add all currently selected nodes.")
                            .on_disabled_hover_text("Enter a group name first.")
                            .clicked()
                    {
                        action = Some(ManagerAction::Create {
                            assign_selected: true,
                        });
                    }
                });
                let draft_trimmed = self.new_group_name_draft.trim();
                if !draft_trimmed.is_empty()
                    && self.mesh.groups.values().any(|group| {
                        group.name.trim().to_lowercase() == draft_trimmed.to_lowercase()
                    })
                {
                    ui.weak("Matches existing group — will reuse it.");
                }

                ui.separator();
                if rows.is_empty() {
                    ui.weak("No node groups defined yet. Create one above to organize nodes.");
                } else {
                    ui.strong(format!("Groups ({})", rows.len()));
                    for (row_idx, row) in rows.into_iter().enumerate() {
                        ui.push_id(&row.id, |ui| {
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    if let Some(mut group) = self.mesh.get_group(&row.id).cloned() {
                                        let mut group_changed = false;
                                        let mut has_color = group.color.is_some();
                                        if ui
                                            .checkbox(&mut has_color, "")
                                            .on_hover_text("Toggle optional badge color for this group.")
                                            .changed()
                                        {
                                            group.color = if has_color {
                                                let palette =
                                                    crate::graph::models::NodeGroup::DEFAULT_COLORS;
                                                Some(palette[row_idx % palette.len()])
                                            } else {
                                                None
                                            };
                                            group_changed = true;
                                        }
                                        if let Some(rgba) = &mut group.color {
                                            let mut color = egui::Color32::from_rgba_unmultiplied(
                                                rgba[0], rgba[1], rgba[2], rgba[3],
                                            );
                                            if ui
                                                .color_edit_button_srgba(&mut color)
                                                .on_hover_text("Change the badge color for this group.")
                                                .changed()
                                            {
                                                *rgba = color.to_srgba_unmultiplied();
                                                group_changed = true;
                                            }
                                        }
                                        let draft_id = ui.make_persistent_id(("group_name", self.network_document.epoch));
                                        let mut name = ui.data_mut(|data| data.get_temp::<String>(draft_id))
                                            .unwrap_or_else(|| group.name.clone());
                                        let name_edit = ui.add(
                                            egui::TextEdit::singleline(&mut name).desired_width(180.0),
                                        ).on_hover_text("Rename the group. Press Enter or leave the field to apply.");
                                        if name_edit.changed() {
                                            ui.data_mut(|data| data.insert_temp(draft_id, name.clone()));
                                        }
                                        let name = name.trim();
                                        if name_edit.lost_focus() {
                                            ui.data_mut(|data| data.remove::<String>(draft_id));
                                            let canceled =
                                                ui.input(|i| i.key_pressed(egui::Key::Escape));
                                            if !canceled && name != group.name {
                                                if name.is_empty() || self.mesh.groups.values().any(|other| {
                                                    other.id != group.id && other.name.trim().to_lowercase() == name.to_lowercase()
                                                }) {
                                                    self.error_dialog = Some("Enter a unique, non-empty group name.".to_owned());
                                                } else {
                                                    group.name = name.to_owned();
                                                    group_changed = true;
                                                }
                                            }
                                        }
                                        if group_changed {
                                            self.mesh.add_group(group);
                                            live_field_change = true;
                                        }
                                    }

                                    ui.label(format!(
                                        "{} node{}",
                                        row.member_ids.len(),
                                        if row.member_ids.len() == 1 { "" } else { "s" }
                                    ))
                                    .on_hover_text(format!(
                                        "{} enabled, {} visible on map",
                                        row.enabled_count, row.visible_count
                                    ));
                                });

                                ui.horizontal_wrapped(|ui| {
                                    let any_members = !row.member_ids.is_empty();
                                    let any_enabled = row.enabled_count > 0;
                                    let any_visible = row.visible_count > 0;
                                    if ui
                                        .add_enabled(any_members, egui::Button::new("Select").small())
                                        .on_hover_text("Select every node in this group (hold Shift to append).")
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        let append = ui.input(|i| i.modifiers.shift);
                                        action = Some(ManagerAction::Select(
                                            row.member_ids.clone(),
                                            append,
                                        ));
                                    }
                                    if ui
                                        .add_enabled(
                                            selected_count > 0,
                                            egui::Button::new("+ Selected").small(),
                                        )
                                        .on_hover_text("Add currently selected nodes to this group.")
                                        .on_disabled_hover_text("Select nodes first to add them to this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::AddSelected(row.id.clone()));
                                    }
                                    if ui
                                        .add_enabled(
                                            selected_count > 0 && any_members,
                                            egui::Button::new("- Selected").small(),
                                        )
                                        .on_hover_text("Remove currently selected nodes from this group.")
                                        .on_disabled_hover_text("Select member nodes first to remove them from this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::RemoveSelected(row.id.clone()));
                                    }
                                    if ui
                                        .add_enabled(
                                            any_members,
                                            egui::Button::new(if any_enabled {
                                                "Disable"
                                            } else {
                                                "Enable"
                                            })
                                            .small(),
                                        )
                                        .on_hover_text(if any_enabled {
                                            "Exclude every node in this group from network calculations."
                                        } else {
                                            "Enable every node in this group for network calculations."
                                        })
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::SetEnabled(
                                            row.member_ids.clone(),
                                            !any_enabled,
                                        ));
                                    }
                                    if ui
                                        .add_enabled(
                                            any_members,
                                            egui::Button::new(if any_visible {
                                                "Hide"
                                            } else {
                                                "Show"
                                            })
                                            .small(),
                                        )
                                        .on_hover_text(if any_visible {
                                            "Hide this group's nodes on the map and exclude them from coverage."
                                        } else {
                                            "Show this group's nodes on the map. Enabled radios can contribute to coverage."
                                        })
                                        .on_disabled_hover_text("This group has no member nodes.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::SetHidden(
                                            row.member_ids.clone(),
                                            any_visible,
                                        ));
                                    }
                                    if ui
                                        .small_button("Filter")
                                        .on_hover_text("Filter the left Network panel to show only this group.")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::Filter(row.id.clone()));
                                    }
                                    if ui
                                        .small_button("Delete")
                                        .on_hover_text("Delete this group (nodes are kept and unlinked from this group).")
                                        .clicked()
                                    {
                                        action = Some(ManagerAction::Delete(row.id.clone()));
                                    }
                                });
                            });
                        });
                    }
                }
            });
        });

        if live_field_change {
            self.save_network();
        }

        let settled = !ctx.egui_is_using_pointer() && !ctx.text_edit_focused();
        if (action.is_some() || settled || !is_open) && self.commit_groups_edit() {
            self.save_network();
        }

        if let Some(action) = action {
            match action {
                ManagerAction::Create { assign_selected } => {
                    let name = self.new_group_name_draft.trim().to_string();
                    let color = self
                        .new_group_color_enabled
                        .then_some(self.new_group_color_draft);
                    let members: Vec<_> = if assign_selected {
                        self.selected_nodes.iter().copied().collect()
                    } else {
                        Vec::new()
                    };
                    if self.create_node_group(&name, color, &members).is_some() {
                        self.new_group_name_draft.clear();
                    }
                }
                ManagerAction::Delete(id) => {
                    self.delete_node_group(&id);
                }
                ManagerAction::Select(ids, append) => {
                    if !append {
                        self.selected_nodes.clear();
                    }
                    for id in ids {
                        self.selected_nodes.insert(id);
                    }
                }
                ManagerAction::AddSelected(id) => {
                    let ids: Vec<_> = self.selected_nodes.iter().copied().collect();
                    self.add_nodes_to_groups(&ids, &[id]);
                }
                ManagerAction::RemoveSelected(id) => {
                    let ids: Vec<_> = self.selected_nodes.iter().copied().collect();
                    self.remove_nodes_from_groups(&ids, &[id]);
                }
                ManagerAction::SetEnabled(ids, enabled) => {
                    self.set_nodes_enabled(&ctx, &ids, enabled);
                }
                ManagerAction::SetHidden(ids, hidden) => {
                    self.set_nodes_hidden(&ids, hidden);
                }
                ManagerAction::Filter(id) => {
                    self.node_group_filter = crate::app::NodeGroupFilter::Group(id);
                }
            }
        }

        if !is_open {
            self.show_node_groups_window = false;
            self.groups_edit_baseline = None;
        }
    }

    /// Lists Radio Mobile units that were assigned to several systems; only the first mapping
    /// was kept.
    pub fn show_import_warnings(&mut self, ui: &mut egui::Ui) {
        if let Some(warnings) = self.show_rm_warnings.clone() {
            let ctx = ui.ctx().clone();
            let mut is_open = true;
            let mut close_clicked = false;
            window_layout::fit_to_contents(
                egui::Window::new("Import Warnings")
                .open(&mut is_open)
                .default_width(520.0)
                .min_width(360.0),
                &ctx,
            )
                .show(&ctx, |ui| {
                    // However many units collided, the list takes the room the
                    // window has and OK stays under it.
                    window_layout::scrolling_body_with_footer(
                        ui,
                        |ui| {
                            ui.label("The following units were assigned to multiple systems in the Radio Mobile network.");
                            ui.label("Only the first mapped system was retained to preserve detail:");
                            ui.add_space(8.0);
                            for w in warnings {
                                ui.label(format!("- {}", w));
                            }
                        },
                        |ui| {
                            if ui.button("OK")
                                .on_hover_text("Dismiss this dialog")
                                .clicked() {
                                close_clicked = true;
                            }
                        },
                    );
                });
            if !is_open || close_clicked {
                self.show_rm_warnings = None;
            }
        }
    }

    /// Per-node "keep ours / use theirs" chooser for Radio Mobile import collisions. Closing
    /// the window discards pending choices.
    pub fn show_rm_import_collisions(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.rm_import_collisions = None;
            return;
        }
        let Some(conflicts) = self.rm_import_collisions.as_mut() else {
            return;
        };

        let collisions = &mut conflicts.collisions;
        let mut is_open = true;
        let mut apply = false;
        let mut keep_ours = false;
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Radio Mobile Import Conflicts")
            .open(&mut is_open)
            .resizable(true)
            .default_width(560.0)
            .min_width(440.0),
            &ctx,
        )
            .show(&ctx, |ui| {
                // However many nodes collided, the two ways out of this dialog
                // stay below the list rather than off the end of it.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label("Matching node names and coordinates have different settings. Choose which version to keep for each node.");
                        ui.add_space(8.0);
                        for collision in collisions.iter_mut() {
                            ui.strong(&collision.ours.name);
                            ui.label(format!("{:.6}, {:.6}", collision.ours.lat, collision.ours.lon));
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut collision.use_theirs, false, "Keep ours")
                                    .on_hover_text("Keep the node currently in this network");
                                ui.radio_value(&mut collision.use_theirs, true, "Use theirs")
                                    .on_hover_text("Replace this node with the Radio Mobile version");
                            });
                            ui.separator();
                        }
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Keep All Ours")
                                .on_hover_text("Discard every conflicting Radio Mobile node")
                                .clicked()
                            {
                                keep_ours = true;
                            }
                            if ui.button("Apply Selections")
                                .on_hover_text("Apply the chosen Radio Mobile node replacements")
                                .clicked()
                            {
                                apply = true;
                            }
                        });
                    },
                );
            });

        if !is_open || keep_ours {
            self.rm_import_collisions = None;
        } else if apply && let Some(conflicts) = self.rm_import_collisions.take() {
            self.flush_open_node_edit();
            self.commit_groups_edit();
            let mut pairs = Vec::new();
            let mut stale = 0;
            for collision in conflicts
                .collisions
                .into_iter()
                .filter(|collision| collision.use_theirs)
            {
                if self.mesh.get_node(collision.ours.id) == Some(&collision.ours) {
                    pairs.push((collision.ours, collision.theirs));
                } else {
                    stale += 1;
                }
            }
            if !pairs.is_empty() {
                let before = self.mesh.groups.clone();
                let group_ids = self
                    .mesh
                    .resolve_import_group_target(&conflicts.group_target);
                for (_, after) in &mut pairs {
                    for id in &group_ids {
                        after.add_group(id.as_str());
                    }
                    self.mesh.update_node(after.id, after.clone());
                }
                let edit = NetworkCommand::MultipleNodesEdited(pairs);
                let after = self.mesh.groups.clone();
                let command = if before == after {
                    edit
                } else {
                    self.new_group_color_draft = self.mesh.next_default_group_color();
                    NetworkCommand::Compound(vec![
                        NetworkCommand::GroupsChanged { before, after },
                        edit,
                    ])
                };
                self.push_command(command);
                self.save_network();
                self.trigger_recalculation(ui.ctx(), None);
            }
            if stale != 0 {
                self.error_dialog = Some(format!(
                    "Skipped {stale} conflicting sites that changed after the import. Import again to review their current settings."
                ));
            }
        }
    }

    pub fn show_rm_import_no_changes(&mut self, ui: &mut egui::Ui) {
        let Some(node_count) = self.rm_import_no_changes else {
            return;
        };

        let mut is_open = true;
        let mut close_clicked = false;
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Radio Mobile Import")
            .open(&mut is_open)
            .default_width(420.0),
            &ctx,
        )
            .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                ui.label(format!(
                    "This file had {node_count} node{} already in the network, but it contains no changes.",
                    if node_count == 1 { "" } else { "s" }
                ));
                if ui.button("OK")
                    .on_hover_text("Dismiss this import result")
                    .clicked()
                {
                    close_clicked = true;
                }
            }));
        if !is_open || close_clicked {
            self.rm_import_no_changes = None;
        }
    }

    /// Reports what merging another network file did: what came in, what was
    /// left alone, and anything the merge had to rewrite to fit.
    pub fn show_network_merge_report(&mut self, ui: &mut egui::Ui) {
        let Some(mut report) = self.network_merge_report.take() else {
            return;
        };
        let file_name = report
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| report.path.display().to_string());
        let plural = |count: usize| if count == 1 { "" } else { "s" };

        let mut is_open = true;
        let mut close_clicked = false;
        let group_target_empty = std::cell::Cell::new(report.group_target.is_empty());
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new("Network Import")
            .open(&mut is_open)
            .resizable(true)
            .default_width(540.0)
            .min_width(420.0),
            &ctx,
        )
            .show(&ctx, |ui| {
                let result = &report.result;
                // The report is as long as the file made it, so OK sits below
                // it rather than at the end of a scroll.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                if result.changed_network() {
                    ui.label(format!(
                        "Imported {} node{} from {file_name}.",
                        result.added_nodes,
                        plural(result.added_nodes)
                    ));
                } else {
                    ui.label(format!(
                        "Nothing was imported from {file_name}. Every node in it is already in this network."
                    ));
                }
                if result.added_systems > 0 {
                    ui.label(format!(
                        "Added {} system profile{}.",
                        result.added_systems,
                        plural(result.added_systems)
                    ));
                }
                if result.groups_added > 0 {
                    ui.label(format!(
                        "Imported {} node group{}.",
                        result.groups_added,
                        plural(result.groups_added)
                    ));
                }
                if result.added_links > 0 {
                    ui.label(format!(
                        "Carried over {} calculated link{}, which are being recalculated against this network's settings.",
                        result.added_links,
                        plural(result.added_links)
                    ));
                }
                if !result.added_node_ids.is_empty() {
                    ui.separator();
                    let common = common_group_names(&self.mesh, &result.added_node_ids);
                    if !common.is_empty() {
                        ui.weak(format!("Already in group(s): {}", common.join(", ")));
                    }
                    show_import_group_picker_ui(
                        ui,
                        "merge_report_group_picker",
                        &self.mesh,
                        &mut report.group_target,
                        Some(&report.default_group_suggestion),
                    );
                    group_target_empty.set(report.group_target.is_empty());
                }
                if result.added_nodes > 0 {
                    ui.label("Choose View \u{2192} Fit to Active Nodes to bring the imported sites into view.");
                }
                if let Some(frequency_mhz) = result.frequency_mismatch_mhz {
                    ui.add_space(6.0);
                    ui.colored_label(
                        egui::Color32::from_rgb(235, 160, 0),
                        format!(
                            "That file plans on {frequency_mhz:.3} MHz, but this network is on {:.3} MHz. The imported nodes are modeled on this network's frequency.",
                            self.mesh.frequency_mhz
                        ),
                    )
                    .on_hover_text(
                        "Change the operating frequency under Settings if the imported nodes should be modeled on theirs.",
                    );
                }
                if !result.renamed_systems.is_empty() {
                    ui.add_space(6.0);
                    ui.strong("Renamed system profiles");
                    ui.label(
                        "This network already had a different system profile under these IDs, so the imported ones came in under new ones.",
                    );
                    for renamed in &result.renamed_systems {
                        ui.label(format!(
                            "- {} ({} \u{2192} {})",
                            renamed.name, renamed.from_id, renamed.to_id
                        ));
                    }
                }
                if !result.skipped_nodes.is_empty() {
                    ui.add_space(6.0);
                    ui.strong(format!(
                        "{} node{} already in this network",
                        result.skipped_nodes.len(),
                        plural(result.skipped_nodes.len())
                    ));
                    ui.label(
                        "A node with each of these names was already here, so the imported version was left out rather than overwriting yours.",
                    )
                    .on_hover_text("Rename either node and import again if you want both versions.");
                    for name in result.skipped_nodes.iter().take(MERGE_REPORTED_NAMES) {
                        ui.label(format!("- {name}"));
                    }
                    let extra = result
                        .skipped_nodes
                        .len()
                        .saturating_sub(MERGE_REPORTED_NAMES);
                    if extra > 0 {
                        ui.label(format!("...and {extra} more."));
                    }
                }
                if result.cleared_azimuth_targets > 0 {
                    ui.add_space(6.0);
                    ui.label(format!(
                        "{} antenna{} aimed at a node that was not imported, so the azimuth lock was dropped and the stored azimuth is used instead.",
                        result.cleared_azimuth_targets,
                        plural(result.cleared_azimuth_targets)
                    ))
                    .on_hover_text(
                        "Aim these antennas again from the node editor if they should track a node in this network.",
                    );
                }
                    },
                    |ui| {
                        let ok_label = if group_target_empty.get() {
                            "OK"
                        } else {
                            "Assign Groups & OK"
                        };
                        if ui
                            .button(ok_label)
                            .on_hover_text(if group_target_empty.get() {
                                "Dismiss this import report"
                            } else {
                                "Assign the selected node group(s) to the imported nodes and close"
                            })
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
        if close_clicked {
            if !report.group_target.is_empty() && !report.result.added_node_ids.is_empty() {
                self.apply_import_group_target_to_nodes(
                    &report.result.added_node_ids,
                    &report.group_target,
                );
            }
        } else if is_open {
            self.network_merge_report = Some(report);
        }
    }

    /// Post-import dialog for Radio Mobile and Legacy Site List imports, allowing
    /// the imported nodes to be placed into existing or newly created groups.
    pub fn show_node_import_report(&mut self, ui: &mut egui::Ui) {
        let Some(mut report) = self.node_import_report.take() else {
            return;
        };
        let mut is_open = true;
        let mut close_clicked = false;
        let group_target_empty = std::cell::Cell::new(report.group_target.is_empty());
        let ctx = ui.ctx().clone();
        window_layout::fit_to_contents(
            egui::Window::new(&report.title)
                .open(&mut is_open)
                .resizable(true)
                .default_width(500.0)
                .min_width(380.0),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.label(&report.summary);
                    if !report.node_ids.is_empty() {
                        ui.separator();
                        let common = common_group_names(&self.mesh, &report.node_ids);
                        if !common.is_empty() {
                            ui.weak(format!("Already in group(s): {}", common.join(", ")));
                        }
                        show_import_group_picker_ui(
                            ui,
                            "node_import_report_group_picker",
                            &self.mesh,
                            &mut report.group_target,
                            Some(&report.default_group_suggestion),
                        );
                        group_target_empty.set(report.group_target.is_empty());
                    }
                },
                |ui| {
                    let ok_label = if group_target_empty.get() {
                        "OK"
                    } else {
                        "Assign Groups & OK"
                    };
                    if ui
                        .button(ok_label)
                        .on_hover_text(if group_target_empty.get() {
                            "Dismiss this import report"
                        } else {
                            "Assign the selected node group(s) to the imported nodes and close"
                        })
                        .clicked()
                    {
                        close_clicked = true;
                    }
                },
            );
        });

        if close_clicked {
            if !report.group_target.is_empty() && !report.node_ids.is_empty() {
                self.apply_import_group_target_to_nodes(&report.node_ids, &report.group_target);
            }
        } else if is_open {
            self.node_import_report = Some(report);
        }
    }

    pub fn show_migration_warning(&mut self, ui: &mut egui::Ui) {
        if let Some(warning) = self.migration_warning.clone() {
            let mut is_open = true;
            let mut close_clicked = false;
            let ctx = ui.ctx().clone();
            window_layout::fit_to_contents(
                egui::Window::new("Network Migration")
                    .open(&mut is_open)
                    .default_width(480.0)
                    .min_width(320.0),
                &ctx,
            )
            .show(&ctx, |ui| {
                // A migration notice lists every change the file needed, so
                // it scrolls rather than pushing OK off screen.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&warning);
                    },
                    |ui| {
                        if ui
                            .button("OK")
                            .on_hover_text("Dismiss this migration notice")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
            if !is_open || close_clicked {
                self.migration_warning = None;
            }
        }
    }

    pub fn show_error_dialog(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.error_dialog.clone() {
            let mut is_open = true;
            let mut close_clicked = false;
            let ctx = ui.ctx().clone();
            window_layout::fit_to_contents(
                egui::Window::new("Error")
                    .open(&mut is_open)
                    .default_width(480.0)
                    .min_width(320.0),
                &ctx,
            )
            .show(&ctx, |ui| {
                // A long message scrolls rather than pushing OK off screen.
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&err);
                    },
                    |ui| {
                        if ui
                            .button("OK")
                            .on_hover_text("Dismiss this error message")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    },
                );
            });
            if !is_open || close_clicked {
                self.error_dialog = None;
            }
        }
    }

    /// One-time notice that the saved cache budgets could not be read, so automatic eviction is
    /// off until the user saves valid limits (see `CacheBudgetActivation`).
    pub(crate) fn show_cache_budget_warning(&mut self, ui: &mut egui::Ui) {
        if !self.cache_budget_state.show_warning {
            return;
        }
        let Some(warning) = self.cache_budget_state.warning.clone() else {
            return;
        };
        let mut is_open = true;
        let mut open_settings = false;
        let mut dismiss = false;
        window_layout::fit_to_contents(
            egui::Window::new("Cache limits are disabled")
            .open(&mut is_open)
            .default_width(520.0)
            .min_width(320.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(&warning);
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .button("Open cache settings")
                                .on_hover_text(
                                    "Choose and save valid cache limits in Terrain & Geodata Settings",
                                )
                                .clicked()
                            {
                                open_settings = true;
                            }
                            if ui
                                .button("Dismiss")
                                .on_hover_text(
                                    "Close this warning; the cache settings still show the load failure",
                                )
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    },
                );
            });
        if open_settings {
            self.show_terrain_settings_window = true;
        }
        if open_settings || dismiss || !is_open {
            self.cache_budget_state.show_warning = false;
        }
    }

    pub(crate) fn show_settings_save_error(&mut self, ui: &mut egui::Ui) {
        let Some((kind, error)) = self
            .settings_save_state
            .errors
            .iter()
            .next()
            .map(|(kind, error)| (*kind, error.clone()))
        else {
            return;
        };
        let mut is_open = true;
        let mut retry = false;
        let mut dismiss = false;
        window_layout::fit_to_contents(
            egui::Window::new("Settings were not saved")
                .open(&mut is_open)
                .default_width(600.0)
                .min_width(320.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            // The reason an operating system gives can be long, so it
            // scrolls instead of pushing the two choices off screen.
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.heading(format!("{} could not be saved", kind.label()));
                    ui.label(if kind == crate::app::SettingsSaveKind::CacheDirectory {
                        "The new cache location was not applied. RidgeCast is still using its previous cache location."
                    } else {
                        "Your current choices remain in this session, but may be lost when RidgeCast closes."
                    });
                    ui.separator();
                    ui.label(&error);
                },
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("Retry")
                            .on_hover_text("Save the current settings again and refresh the troubleshooting checks if saving fails")
                            .clicked()
                        {
                            retry = true;
                        }
                        if ui
                            .button("Copy diagnostic details")
                            .on_hover_text("Copy the settings name, destination path, checks, and original error for troubleshooting")
                            .clicked()
                        {
                            ui.ctx().copy_text(format!("RidgeCast {}\n{} could not be saved\n\n{error}", crate::version::short(), kind.label()));
                        }
                        if ui
                            .button("Dismiss")
                            .on_hover_text("Close this message without saving; dismissing does not fix the save failure")
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                },
            );
        });
        if retry {
            self.retry_settings_save(kind);
        } else if dismiss || !is_open {
            self.settings_save_state.errors.remove(&kind);
        }
    }

    /// Link budget for the selected link. Terrain details come from a worker started by
    /// `request_selected_link_details`; the budget rows use the stored `path_loss_db`, so a link
    /// that has not been calculated shows no totals. Closing clears all selected-link state.
    pub fn show_selected_link_window(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::MapViewport),
            || {
                if let Some((src_id, dst_id)) = self.selected_link {
                    self.request_selected_link_details(src_id, dst_id);
                    let mut is_open = true;
                    let ctx = ui.ctx().clone();
                    let src_name = self
                        .mesh
                        .get_node(src_id)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|| src_id.to_string());
                    let dst_name = self
                        .mesh
                        .get_node(dst_id)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|| dst_id.to_string());
                    window_layout::fit_to_contents(
                        egui::Window::new(format!("Link Details: {} <-> {}", src_name, dst_name))
                            .id(egui::Id::new("link_details"))
                            .open(&mut is_open)
                            .default_width(460.0)
                            .min_width(360.0),
                        &ctx,
                    )
                    .show(&ctx, |ui| {
                        window_layout::scrolling_body(ui, |ui| {
                            if let (Some(src), Some(dst)) = (
                                self.mesh.resolve_node(src_id),
                                self.mesh.resolve_node(dst_id),
                            ) {
                                let distance_m = crate::engine::terrain::haversine_distance_m(
                                    src.lat, src.lon, dst.lat, dst.lon,
                                );
                                // Free-space path loss in dB for km and MHz: 20log10(d) + 20log10(f) + 32.44.
                                let fspl = 20.0 * (distance_m / 1000.0).log10()
                                    + 20.0 * self.mesh.frequency_mhz.log10()
                                    + 32.44;
                                ui.label(format!(
                                    "Distance: {}",
                                    self.unit_system.distance(distance_m)
                                ));
                                ui.label(format!("Free Space Path Loss: {:.1} dB", fspl));

                                if let Some(details) =
                                    self.selected_link_details.as_ref().filter(|details| {
                                        details.source_id == src_id && details.target_id == dst_id
                                    })
                                {
                                    ui.label(format!(
                                        "Terrain Source: {}",
                                        details.terrain_source_summary
                                    ));
                                    if self.land_cover_config.enabled {
                                        ui.label(format!(
                                            "Land Cover Loss: {:.1} dB",
                                            details.land_cover_loss_db
                                        ));
                                    } else if super::interface_level::shows(
                                        crate::app::InterfaceLevel::Advanced,
                                    ) {
                                        ui.label("Land Cover Loss: Disabled (Enable in Settings)");
                                    } else {
                                        ui.label("Land Cover Loss: Disabled");
                                    }
                                } else {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label("Evaluating terrain and land cover...");
                                    });
                                }

                                ui.separator();

                                let tx_bearing = crate::graph::models::bearing_deg(
                                    src.lat, src.lon, dst.lat, dst.lon,
                                );
                                let rx_bearing = crate::graph::models::bearing_deg(
                                    dst.lat, dst.lon, src.lat, src.lon,
                                );
                                let tx_power = src.tx_power_dbm;
                                let ray_elevation = self
                                    .selected_link_details
                                    .as_ref()
                                    .filter(|details| {
                                        details.source_id == src_id && details.target_id == dst_id
                                    })
                                    .map(|details| details.geometric_ray_elevation_deg)
                                    .unwrap_or(0.0);
                                let tx_gain = src.gain_for_ray_dbi(tx_bearing, ray_elevation);
                                let sys_loss = src.system_loss_db;
                                let rx_sens = dst.rx_sensitivity_dbm;
                                let rx_gain = dst.gain_for_ray_dbi(rx_bearing, -ray_elevation);

                                // Show the off-boresight penalty so a directional
                                // antenna that is aimed elsewhere is obvious here.
                                let gain_note = |profile: &ResolvedNodeProfile, bearing: f64| {
                                    if profile.antenna_directional {
                                        format!(
                                            " ({:.1} dBi boresight at {:.0}°, path bearing {:.0}°)",
                                            profile.antenna_gain_dbi,
                                            profile.antenna_azimuth_deg,
                                            bearing
                                        )
                                    } else {
                                        String::new()
                                    }
                                };

                                ui.label(format!("TX Power: {:.1} dBm", tx_power));
                                ui.label(format!(
                                    "TX Gain: {:.1} dBi{}",
                                    tx_gain,
                                    gain_note(&src, tx_bearing)
                                ));
                                ui.label(format!("System Loss: {:.1} dB", sys_loss));
                                ui.label(format!(
                                    "RX Gain: {:.1} dBi{}",
                                    rx_gain,
                                    gain_note(&dst, rx_bearing)
                                ));
                                ui.label(format!("RX Sensitivity: {:.1} dBm", rx_sens));

                                ui.separator();
                                let mut l1_loss = None;
                                for link in self.mesh.links() {
                                    if link.source_id == src_id && link.target_id == dst_id {
                                        l1_loss = Some(link.path_loss_db);
                                    }
                                }
                                if let Some(total_loss) = l1_loss {
                                    ui.label(format!("Total Path Loss: {:.1} dB", total_loss));
                                    ui.label(format!(
                                        "Terrain/Diffraction Loss: {:.1} dB",
                                        total_loss - fspl
                                    ));
                                    let received_power =
                                        tx_power + tx_gain - sys_loss - total_loss + rx_gain;
                                    ui.label(format!("Received Power: {:.1} dBm", received_power));
                                    ui.label(format!(
                                        "Fade Margin (SNR): {:.1} dB",
                                        received_power - rx_sens
                                    ));
                                } else {
                                    ui.label("Link not viable or uncalculated.");
                                }
                            }
                        })
                    });
                    if !is_open {
                        self.selected_link = None;
                        self.selected_link_eval = None;
                        self.selected_link_details = None;
                        self.selected_link_details_pending = None;
                        self.selected_link_details_rx = None;
                    }
                }
            },
        );
    }

    /// Confirms a visible-area terrain download. The state is `(bounds, tile count, capped)`;
    /// `capped` means the request was cut to the tiles nearest the center.
    pub fn show_download_area_confirm(&mut self, ui: &mut egui::Ui) {
        let Some((bounds, count, capped)) = self.show_download_area_confirm else {
            return;
        };
        let ctx = ui.ctx().clone();
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Download Visible Terrain")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if count == 0 {
                    ui.label("All terrain for the visible area is already downloaded.");
                    if ui
                        .button("OK")
                        .on_hover_text("Dismiss this dialog")
                        .clicked()
                    {
                        self.show_download_area_confirm = None;
                    }
                    return;
                }

                if capped {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 160, 30),
                        format!(
                            "The visible area is very large. Only the {} tiles nearest the \
                             center will download — zoom in to grab the rest in parts.",
                            count
                        ),
                    );
                } else {
                    ui.label(format!(
                        "Download {} terrain tile{} for the visible area?",
                        count,
                        if count == 1 { "" } else { "s" }
                    ));
                }
                ui.label(
                    egui::RichText::new(
                        "Full-detail tiles can be large (10m mirror tiles are ~400 MB each).",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Download")
                        .on_hover_text("Start downloading terrain tiles in the background.")
                        .clicked()
                    {
                        self.terrain_manager.prefetch_area(bounds);
                        self.show_download_area_confirm = None;
                        self.show_downloads_dialog = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Close this dialog without downloading.")
                        .clicked()
                    {
                        self.show_download_area_confirm = None;
                    }
                });
            })
        });
        if !open {
            self.show_download_area_confirm = None;
        }
    }

    /// Land-cover counterpart of `show_download_area_confirm`.
    pub fn show_land_cover_download_area_confirm(&mut self, ui: &mut egui::Ui) {
        let Some((bounds, count, capped)) = self.show_land_cover_download_area_confirm else {
            return;
        };
        let ctx = ui.ctx().clone();
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Download Visible Land Cover")
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if count == 0 {
                    ui.label("All land cover data for the visible area is already downloaded.");
                    if ui
                        .button("OK")
                        .on_hover_text("Dismiss this dialog")
                        .clicked()
                    {
                        self.show_land_cover_download_area_confirm = None;
                    }
                    return;
                }

                if capped {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 160, 30),
                        format!(
                            "The visible area is very large. Only the {} tiles nearest the \
                             center will download — zoom in to grab the rest in parts.",
                            count
                        ),
                    );
                } else {
                    ui.label(format!(
                        "Download {} land cover tile{} for the visible area?",
                        count,
                        if count == 1 { "" } else { "s" }
                    ));
                }
                ui.label(
                    egui::RichText::new("Land cover tiles can be large.")
                        .weak()
                        .small(),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Download")
                        .on_hover_text("Start downloading land cover tiles in the background.")
                        .clicked()
                    {
                        self.land_cover_manager.prefetch_area(bounds);
                        self.show_land_cover_download_area_confirm = None;
                        self.show_downloads_dialog = true;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Close this dialog without downloading.")
                        .clicked()
                    {
                        self.show_land_cover_download_area_confirm = None;
                    }
                });
            })
        });
        if !open {
            self.show_land_cover_download_area_confirm = None;
        }
    }

    /// "Prepare Offline Area": checks which terrain and land-cover tiles a region still lacks
    /// (on a worker, no download) and can then start the downloads. Polled every frame, even
    /// when closed, so a running preparation keeps updating its progress.
    pub fn show_offline_area_window(&mut self, ui: &mut egui::Ui) {
        self.offline_area
            .poll(&self.terrain_manager, &self.land_cover_manager);
        if self.offline_area.needs_progress_check() {
            self.offline_area.check(
                self.terrain_manager.clone(),
                self.land_cover_manager.clone(),
                crate::app::repaint_wake(ui.ctx()),
            );
        }
        if !self.offline_area.open {
            if self.offline_area.preparing {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(2));
            }
            return;
        }

        let mut open = self.offline_area.open;
        window_layout::fit_to_contents(
            egui::Window::new("Prepare Offline Area")
            .open(&mut open)
            .default_width(400.0)
            .min_width(360.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::OfflineArea);
                ui.label("Choose the geographic region to have available before disconnecting.")
                    .on_hover_text("Coordinates are decimal degrees. The region is independent of the current map viewport after selection.");
                let editing = !self.offline_area.preparing && !self.offline_area.checking();
                if ui.add_enabled(editing && self.visible_bounds.is_some(), egui::Button::new("Use Visible Map"))
                    .on_hover_text("Copy the current map extent into the editable region coordinates.")
                    .clicked()
                    && let Some((west, south, east, north)) = self.visible_bounds
                {
                    self.offline_area.select(crate::engine::terrain::RasterBounds { west, south, east, north });
                }

                let mut changed = false;
                ui.add_enabled_ui(editing, |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.west).speed(0.01).prefix("West "))
                            .on_hover_text("Western longitude in degrees, from -180 to 180.").changed();
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.east).speed(0.01).prefix("East "))
                            .on_hover_text("Eastern longitude in degrees, greater than west.").changed();
                    });
                    ui.horizontal(|ui| {
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.south).speed(0.01).prefix("South "))
                            .on_hover_text("Southern latitude in degrees, from -90 to 90.").changed();
                        changed |= ui.add(crate::app::ui::drag_value(&mut self.offline_area.north).speed(0.01).prefix("North "))
                            .on_hover_text("Northern latitude in degrees, greater than south.").changed();
                    });
                });
                if changed {
                    self.offline_area.changed();
                }
                if self.offline_area.bounds().is_none() {
                    ui.colored_label(egui::Color32::YELLOW, "Enter west < east and south < north within valid longitude and latitude ranges.");
                }

                let offline = self.terrain_manager.download_control_state()
                    == crate::engine::download_tracker::DownloadControlState::Offline;
                let checking = self.offline_area.checking();
                if ui.add_enabled(editing && self.offline_area.bounds().is_some(), egui::Button::new("Check Availability"))
                    .on_hover_text("Inspect terrain and land-cover tile files for these coordinates on a background worker. No download starts.")
                    .clicked()
                {
                    self.offline_area.check(self.terrain_manager.clone(), self.land_cover_manager.clone(), crate::app::repaint_wake(ui.ctx()));
                }
                if checking {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking local cache…");
                    });
                }

                if let Some(report) = self.offline_area.report {
                    ui.separator();
                    ui.small(format!("Cache snapshot checked {}s ago", report.checked_at.elapsed().as_secs()));
                    if report.terrain_applicable {
                        ui.label(format!("Terrain: {} tile{} missing{}", report.terrain_missing,
                        if report.terrain_missing == 1 { "" } else { "s" },
                        if report.terrain_capped { " (count capped)" } else { "" }))
                        .on_hover_text("The worker checked the terrain tiles selected by the current terrain source configuration.");
                    } else {
                        ui.label("Terrain: no downloadable provider tiles apply to these bounds.");
                    }
                    if report.land_cover_applicable {
                        ui.label(format!("Land cover: {} tile{} missing{}", report.land_cover_missing,
                        if report.land_cover_missing == 1 { "" } else { "s" },
                        if report.land_cover_capped { " (count capped)" } else { "" }))
                        .on_hover_text("The worker checked local NLCD land-cover tile files for this region.");
                    } else {
                        ui.label("Land cover: the NLCD download region does not include these bounds.");
                    }
                    if report.capped() {
                        ui.colored_label(egui::Color32::YELLOW,
                            "This region exceeds a per-request tile limit. Choose a smaller region and prepare it in parts.");
                    } else if self.offline_area.preparing {
                        ui.label("Preparing area… remaining counts update as files arrive.");
                    } else if report.ready() {
                        ui.colored_label(egui::Color32::LIGHT_GREEN,
                            "All checked terrain and NLCD tile files were on disk.");
                    } else if self.offline_area.cancelled {
                        ui.label("Preparation stopped. Check availability again before disconnecting.");
                    } else if report.has_missing_tiles() {
                        ui.label("Some required tiles are missing. Prepare the region while online.");
                    }
                }
                if let Some(error) = &self.offline_area.error {
                    ui.colored_label(egui::Color32::RED, error);
                }
                if offline {
                    ui.label("Work Offline is enabled. Disable it in Downloads to fetch missing files.");
                }
                ui.label(egui::RichText::new(
                    "Checks downloadable terrain and NLCD tile files. Use Task Readiness to sample registered local rasters and other calculation inputs."
                ).small().weak());

                ui.separator();
                ui.horizontal(|ui| {
                    let can_prepare = !offline && !checking && !self.offline_area.preparing
                        && self.offline_area.report.is_some_and(|report| report.has_missing_tiles() && !report.capped());
                    if ui.add_enabled(can_prepare, egui::Button::new("Download Missing Tiles"))
                        .on_hover_text("Start background downloads for the selected terrain and land-cover region. Counts refresh from disk until both reach zero.")
                        .clicked()
                        && let Some(bounds) = self.offline_area.bounds()
                    {
                        self.offline_area.preparing = true;
                        self.offline_area.cancelled = false;
                        self.offline_area.error = None;
                        self.offline_area.last_progress = Some(std::time::Instant::now());
                        self.offline_area.download_generation = Some(
                            crate::engine::download_tracker::cancel_all_generation(),
                        );
                        self.terrain_manager.prefetch_area(bounds);
                        self.land_cover_manager.prefetch_area(bounds);
                        self.show_downloads_dialog = true;
                    }
                    if ui.add_enabled(self.offline_area.preparing, egui::Button::new("Cancel Downloads"))
                        .on_hover_text("Cancel all active downloads, including work started outside this area, then leave the partial cache available.")
                        .clicked()
                    {
                        self.terrain_manager.cancel_downloads();
                        self.offline_area.preparing = false;
                        self.offline_area.cancelled = true;
                        self.offline_area.download_generation = None;
                        self.offline_area.check(self.terrain_manager.clone(), self.land_cover_manager.clone(), crate::app::repaint_wake(ui.ctx()));
                    }
                    if ui.button("Open Downloads")
                        .on_hover_text("Inspect transfer progress, failures, and the Work Offline switch.")
                        .clicked()
                    {
                        self.show_downloads_dialog = true;
                    }
                });
            }));
        self.offline_area.open = open;
        if self.offline_area.checking() || self.offline_area.preparing {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(2));
        }
    }

    /// Warns before a coverage run whose terrain cannot fit in the tile cache.
    ///
    /// Over-budget runs still complete, but every tile beyond the budget gets
    /// evicted and re-decoded on the next pass over it — seconds of work per
    /// ~467 MB tile, repeatedly. Cheaper to say so up front than to let the
    /// user watch it crawl.
    pub fn show_coverage_cache_warning(&mut self, ui: &mut egui::Ui) {
        let Some(pending) = self.pending_coverage_request.take() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let estimate = pending.estimate;
        // Put it back unless a button below resolves it.
        let mut still_pending = true;
        let mut open = true;

        window_layout::fit_to_contents(
            egui::Window::new("Coverage Exceeds Tile Cache")
            .open(&mut open)
            .collapsible(false)
            .resizable(false),
            &ctx,
        )
            .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                ui.label(format!(
                    "This coverage needs about {:.1} GB of terrain in memory at once, but the \
                     tile cache holds {:.1} GB.",
                    estimate.required_gb(),
                    estimate.budget_gb(),
                ));
                ui.add_space(4.0);
                ui.colored_label(
                    egui::Color32::from_rgb(230, 160, 30),
                    "Running it anyway will be very slow: terrain that does not fit gets \
                     decoded, dropped, and decoded again on every pass.",
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "You can raise the cache in Settings → Terrain & Geodata Settings → Memory & Disk Budgets → Decoded Tile Memory.",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if let Some(radius_m) = estimate.fitted_radius_m
                        && ui
                            .button(format!("Shrink to {}", self.unit_system.distance(radius_m)))
                            .on_hover_text(
                                "Save range overrides for the network sites in this run, then calculate. Only ranges above the cap shrink. You can undo the overrides.",
                            )
                            .clicked()
                    {
                        self.shrink_coverage_to_fit(&ctx, &pending.nodes, radius_m);
                        still_pending = false;
                    }
                    if ui
                        .button("Open Settings")
                        .on_hover_text("Open Settings to adjust the tile cache memory budget.")
                        .clicked()
                    {
                        self.show_settings_window = true;
                        still_pending = false;
                    }
                    if ui
                        .button("Calculate anyway")
                        .on_hover_text("Run the full coverage. Expect this to take a long time.")
                        .clicked()
                    {
                        self.start_confirmed_coverage(&ctx, pending.nodes.clone());
                        still_pending = false;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Cancel this coverage calculation.")
                        .clicked()
                    {
                        still_pending = false;
                    }
                });
            }));

        if !open {
            still_pending = false;
        }

        if still_pending {
            self.pending_coverage_request = Some(pending);
        }
    }

    /// Modal unsaved-changes prompt shared by every document transition (new, open, import,
    /// install update). Stays up as a "checking" modal while the close check runs.
    pub fn show_new_network_confirm(&mut self, ui: &mut egui::Ui) {
        if !self.show_new_network_confirm && self.network_close_rx.is_none() {
            return;
        }
        let ctx = ui.ctx().clone();
        let busy = self.network_close_rx.is_some()
            || self.document_save.is_saving()
            || self.online_networks.is_saving();
        let dialog = egui::Modal::new(egui::Id::new("new_network_confirm"))
            .show(&ctx, |ui| {
                ui.set_width(440.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
                crate::app::ui::window_layout::scrolling_body(ui, |ui| {
                    if !self.show_new_network_confirm {
                        ui.label("Checking for unsaved changes…");
                        return;
                    }
                    ui.heading("Unsaved Network Changes");
                    let online = self.is_online_network();
                    let changes = self.network_document.close_online_changes;
                    let local_only = online && changes.is_some_and(|changes| changes.local && !changes.shared);
                    if local_only {
                        ui.label("This network has unsaved changes that stay on this computer, such as coverage settings or overlays.");
                    } else {
                        ui.label("The current network has unsaved changes. Save them before continuing?");
                    }
                    if online {
                        if !local_only && changes.is_some_and(|changes| changes.local) {
                            ui.label("Save Online sends the shared edits. Use a local copy to keep changes that stay on this computer.");
                        }
                        ui.label("Save Local Copy keeps this network open. Start your previous action again after the copy is saved.");
                    }
                    if busy {
                        ui.label("Please wait…");
                    }
                    if let Some(error) = &self.network_document.close_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                    ui.horizontal_wrapped(|ui| {
                        let wait = "Wait for the current operation to finish.";
                        let save_blocked = if busy {
                            Some(wait)
                        } else if local_only {
                            Some("These changes stay on this computer. Save a local copy to keep them.")
                        } else if online {
                            self.online_save_blocker()
                        } else {
                            None
                        };
                        if ui.add_enabled(save_blocked.is_none(), egui::Button::new(if online { "Save Online" } else { "Save" }))
                            .on_hover_text(if online {
                                "Send your changes to the shared host and continue after it confirms the save."
                            } else {
                                "Save the current network and continue after the file is written."
                            })
                            .on_disabled_hover_text(save_blocked.unwrap_or(wait))
                            .clicked()
                        {
                            self.save_and_new_network(&ctx);
                        }
                        if online
                            && ui.add_enabled(!busy && !self.online_networks.is_busy(), egui::Button::new("Save Local Copy…"))
                                .on_hover_text("Save this draft to a separate file. The current network stays open. Start your previous action again after checking the copy.")
                                .on_disabled_hover_text(wait)
                                .clicked()
                        {
                            self.cancel_document_transition();
                            self.request_online_copy(&ctx);
                        }
                    });
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        let wait = "Wait for the current operation to finish.";
                        if ui.add_enabled(!busy, egui::Button::new("Cancel"))
                            .on_hover_text("Keep working on the current network.")
                            .on_disabled_hover_text(wait)
                            .clicked()
                        {
                            self.cancel_document_transition();
                        }
                        if ui.add_enabled(!busy, egui::Button::new(egui::RichText::new("Discard Changes").color(ui.visuals().error_fg_color)))
                            .on_hover_text("Continue without saving the remaining changes.")
                            .on_disabled_hover_text(wait)
                            .clicked()
                        {
                            self.continue_document_transition(&ctx);
                        }
                    });
                });
            });
        if !busy && dialog.should_close() {
            self.cancel_document_transition();
        }
    }
    /// Confirms deletion of several nodes. The target ids were captured when the prompt opened
    /// and are dropped if the document epoch has since changed; one undo entry restores all.
    pub fn show_delete_nodes_confirm(&mut self, ui: &mut egui::Ui) {
        if !self.can_edit_shared_nodes() {
            self.show_delete_nodes_confirm = None;
            return;
        }
        if let Some(pending) = self.show_delete_nodes_confirm.clone() {
            let Some(ids) = pending.targets(self.network_document.epoch) else {
                self.show_delete_nodes_confirm = None;
                return;
            };
            let ctx = ui.ctx().clone();
            let mut close = false;
            let mut delete = false;
            let dialog =
                egui::Modal::new(egui::Id::new("confirm_node_deletion")).show(&ctx, |ui| {
                    ui.heading("Confirm Deletion");
                    ui.label(format!(
                        "Delete {} nodes from this network? You can undo this change.",
                        ids.len()
                    ));
                    ui.horizontal(|ui| {
                        if ui
                            .button("Delete")
                            .on_hover_text(
                                "Delete the nodes captured when this confirmation opened.",
                            )
                            .clicked()
                        {
                            delete = true;
                            close = true;
                        }
                        if ui
                            .button("Cancel")
                            .on_hover_text("Keep the selected nodes.")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            if delete {
                let removed_items = crate::app::actions::capture_removed_nodes(&self.mesh, ids);
                crate::app::actions::remove_nodes_again(&mut self.mesh, &removed_items);
                if !removed_items.is_empty() {
                    self.push_command(NetworkCommand::MultipleNodesRemoved(removed_items));
                }
                for id in ids {
                    self.selected_nodes.remove(id);
                }
                self.forget_missing_nodes();
                self.save_network();
            }
            if close || dialog.should_close() {
                self.show_delete_nodes_confirm = None;
            }
        }
    }

    /// Downloads window: global offline/pause/cancel controls, circuit-breaker notices, and a
    /// per-transfer list. Reads the shared download tracker each frame and repaints on a timer
    /// while transfers are active.
    pub fn show_downloads_dialog(&mut self, ui: &mut egui::Ui) {
        if self.show_downloads_dialog {
            let mut open = self.show_downloads_dialog;
            window_layout::fit_to_contents(
                egui::Window::new("Downloads")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(580.0)
                .min_width(500.0),
                ui.ctx(),
            )
                .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Downloads);
                    use crate::engine::download_tracker::{
                        DownloadControlState, DownloadRecovery, DownloadStatus,
                    };

                    let control_state = self.terrain_manager.download_control_state();
                    let mut offline = control_state == DownloadControlState::Offline;
                    if ui
                        .checkbox(&mut offline, "Work offline")
                        .on_hover_text(
                            "Prevents new data requests, including basemap tiles and geocoding. \
                             Tracked downloads pause at their next checkpoint. Requests already \
                             sent may finish. Cached data stays available.",
                        )
                        .changed()
                    {
                        self.terrain_manager.set_downloads_offline(offline);
                        self.save_terrain_config();
                    }

                    let downloads = crate::engine::download_tracker::get_active_downloads();
                    let total_network_mib_per_s: f64 = downloads.iter().map(|d| d.rate_mib_per_s()).sum();
                    let has_in_progress = downloads
                        .iter()
                        .any(|d| d.status != DownloadStatus::Failed);
                    ui.horizontal(|ui| {
                        match control_state {
                            DownloadControlState::Running => {
                                if ui
                                    .button("⏸ Pause all")
                                    .on_hover_text(
                                        "Momentarily pause active downloads and queued work. \
                                         Downloads can resume where they left off.",
                                    )
                                    .clicked()
                                {
                                    self.terrain_manager.pause_downloads();
                                }
                            }
                            DownloadControlState::Paused => {
                                if ui.button("▶ Resume all")
                                    .on_hover_text("Resume all paused downloads")
                                    .clicked() {
                                    self.terrain_manager.resume_downloads();
                                }
                            }
                            DownloadControlState::Offline => {
                                ui.add_enabled(false, egui::Button::new("⏸ Paused (offline)"));
                            }
                        }
                        if ui
                            .add_enabled(
                                has_in_progress || self.terrain_manager.prefetch_progress().is_some(),
                                egui::Button::new("✖ Cancel all"),
                            )
                            .on_hover_text(
                                "Cancel active downloads and discard queued terrain-prefetch work.",
                            )
                            .clicked()
                        {
                            self.terrain_manager.cancel_downloads();
                            self.selected_download_id = None;
                            self.selected_download_bounds = None;
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.colored_label(
                                if total_network_mib_per_s > 0.0 {
                                    egui::Color32::from_rgb(100, 210, 100)
                                } else {
                                    egui::Color32::GRAY
                                },
                                format!("{:.2} MiB/s", total_network_mib_per_s),
                            )
                            .on_hover_text("Combined network download bandwidth across all active files");
                            ui.label(egui::RichText::new("Total Speed:").strong())
                                .on_hover_text("Total network download bandwidth currently in use");
                        });
                    });
                    ui.separator();

                    // Downloads paused by a circuit breaker are invisible in the
                    // list below, so surface that state prominently.
                    let breakers = self.terrain_manager.circuit_breaker_status();
                    if !breakers.is_empty() {
                        let msg = breakers
                            .iter()
                            .map(|(src, secs)| format!("{} paused {}s", src, secs))
                            .collect::<Vec<_>>()
                            .join(", ");
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                egui::Color32::from_rgb(230, 160, 30),
                                format!("⚠ Repeated errors: {}", msg),
                            );
                            if ui.button("Resume now")
                                .on_hover_text("Immediately resume paused downloads")
                                .clicked() {
                                self.terrain_manager.resume_downloads();
                            }
                        });
                        ui.separator();
                        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                    }

                    let any_running = downloads.iter().any(|d| d.status == DownloadStatus::Running);
                    let failed_count = downloads.iter().filter(|d| d.status == DownloadStatus::Failed).count();
                    let retry_config = (failed_count > 0).then(|| self.terrain_manager.config());
                    let retry_available = |item: &crate::engine::download_tracker::ActiveDownload| {
                        item.status == DownloadStatus::Failed
                            && retry_config.as_ref().is_some_and(|config| item.recovery.enabled(config))
                    };
                    let retry_count = downloads.iter().filter(|item| retry_available(item)).count();
                    let running = self.terrain_manager.download_control_state() == DownloadControlState::Running;
                    let retry_disabled_reason = match self.terrain_manager.download_control_state() {
                        DownloadControlState::Offline => "Turn off Work Offline to retry downloads.",
                        DownloadControlState::Paused => "Resume downloads before retrying.",
                        DownloadControlState::Running => "Enable the download's source in Terrain & Geodata Settings first.",
                    };
                    if any_running {
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
                    }

                    if failed_count > 1 {
                        ui.horizontal(|ui| {
                            if ui.button("Clear all failed")
                                .on_hover_text("Remove all failed downloads from the list")
                                .clicked() {
                                for dl in downloads.iter().filter(|d| d.status == DownloadStatus::Failed) {
                                    crate::engine::download_tracker::unregister_download(&dl.id);
                                }
                            }
                            if ui.add_enabled(running && retry_count > 0, egui::Button::new("Retry supported failures"))
                                .on_hover_text("Retry failed terrain and NLCD transfers from enabled sources. Other failures have their own recovery actions.")
                                .on_disabled_hover_text(if running { "No failed rows can be retried from enabled sources here." } else { retry_disabled_reason })
                                .clicked() {
                                for dl in downloads.iter().filter(|item| retry_available(item)) {
                                    self.retry_tracked_download(dl);
                                }
                            }
                        });
                        ui.separator();
                    }

                    let downloads_advanced = self
                        .surface_level(crate::app::UiSurface::StatusBar)
                        .allows(crate::app::InterfaceLevel::Advanced);
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        if downloads.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(20.0);
                                ui.label(egui::RichText::new("No active downloads").italics().weak());
                                ui.add_space(20.0);
                            });
                        } else {
                            for dl in downloads {
                                let is_selected = self.selected_download_id.as_ref() == Some(&dl.id);
                                let response = ui.push_id(&dl.id, |ui| {
                                    ui.group(|ui| {
                                        download_row::columns(ui, |ui, column| match column {
                                            download_row::Column::Details => {
                                                let is_lidar = dl.download_type.starts_with("LiDAR");
                                                let label_text = if !downloads_advanced && is_lidar {
                                                    "Type: Surface elevation data".to_string()
                                                } else {
                                                    format!("Type: {}", dl.download_type)
                                                };
                                                let type_label = download_row::line(ui, egui::RichText::new(label_text).strong());
                                                if downloads_advanced && dl.download_type.starts_with("LiDAR point cloud") {
                                                    type_label.on_hover_text("This row groups whole compressed EPT point-cloud files. Files include points outside the corridor that are discarded during processing. The byte count is data transferred so far, not the finished LiDAR grid size; the batch has no known total byte count for an ETA.");
                                                }
                                                download_row::line(ui, format!("Resolution: {}", dl.resolution));
                                                download_row::activity(ui, dl.activity.as_deref(), dl.last_update_time.elapsed().as_secs());
                                                download_row::line(ui, format!(
                                                    "Triggered by: {}",
                                                    dl.request_context
                                                        .as_ref()
                                                        .map(crate::engine::download_tracker::DownloadContext::label)
                                                        .unwrap_or_else(|| dl.trigger.label().to_string())
                                                ));
                                                // An explicit button rather than a whole-row click:
                                                // an overlay interact over the row would sit on
                                                // top of the buttons and swallow their clicks.
                                                if ui
                                                    .small_button("Show on map")
                                                    .on_hover_text(
                                                        "Center and zoom the map on what this download is for — \
                                                         the two nodes of a link, every link of a node, or the \
                                                         tile itself — and outline the downloaded area",
                                                    )
                                                    .clicked()
                                                {
                                                    self.selected_download_id = Some(dl.id.clone());
                                                    self.selected_download_bounds = Some(dl.bounds);
                                                    let framed = self.download_focus_bounds(&dl);
                                                    self.fit_bounds(
                                                        framed.west,
                                                        framed.east,
                                                        framed.south,
                                                        framed.north,
                                                    );
                                                }
                                            }
                                            download_row::Column::Timing => {
                                                let (lat, lon) = dl.upper_left_point();
                                                download_row::line(ui, format!("UL Point: {:.2}°, {:.2}°", lat, lon));
                                                let eta_str = match dl.status {
                                                    DownloadStatus::Failed => "Failed".to_string(),
                                                    DownloadStatus::Paused => "Paused".to_string(),
                                                    DownloadStatus::Running => match dl.eta() {
                                                        Some(d) => format!("{:.1}s remaining", d.as_secs_f64()),
                                                        None if dl.total_bytes.is_none() => "ETA unavailable".to_string(),
                                                        None => "Estimating ETA...".to_string(),
                                                    },
                                                };
                                                download_row::line(ui, eta_str);
                                                download_row::line(ui, format!("Rate: {:.2} MiB/s", dl.rate_mib_per_s()))
                                                    .on_hover_text("Current transfer speed for this download in MiB/s");
                                            }
                                            download_row::Column::Progress => {
                                                if let Some(work) = dl.work {
                                                    download_row::work_counts(ui, work);
                                                }
                                                let size_str = match dl.total_bytes {
                                                    Some(total) => format!("{:.2} / {:.2} MB", dl.bytes_downloaded as f64 / 1_048_576.0, total as f64 / 1_048_576.0),
                                                    None => format!("{:.2} MB", dl.bytes_downloaded as f64 / 1_048_576.0),
                                                };

                                                if dl.status == DownloadStatus::Failed {
                                                    download_row::line(ui, egui::RichText::new("Download Failed").color(egui::Color32::from_rgb(220, 50, 50)))
                                                        .on_hover_text(dl.failure_detail.as_deref().unwrap_or("The provider did not complete the transfer."));
                                                    download_row::line(ui, size_str);
                                                    ui.horizontal_wrapped(|ui| {
                                                        if dl.recovery.supports_direct_retry() {
                                                            if ui.add_enabled(running && retry_available(&dl), egui::Button::new("Retry"))
                                                                .on_hover_text("Retry this tile download using the current source settings.")
                                                                .on_disabled_hover_text(retry_disabled_reason)
                                                                .clicked()
                                                            {
                                                                self.retry_tracked_download(&dl);
                                                            }
                                                        } else {
                                                            match dl.recovery {
                                                                DownloadRecovery::Amateur => {
                                                                    if ui.button("Open Amateur Radio").on_hover_text("Open the FCC catalog controls to refresh the database again.").clicked() {
                                                                        self.amateur.show_window = true;
                                                                    }
                                                                }
                                                                DownloadRecovery::Population | DownloadRecovery::Lidar => {
                                                                    if ui.button("Open source settings").on_hover_text("Check the configured source and then rerun the original calculation.").clicked() {
                                                                        if dl.recovery == DownloadRecovery::Population {
                                                                            self.population_manager.clear_failed(&dl.id);
                                                                        }
                                                                        self.show_terrain_settings_window = true;
                                                                    }
                                                                }
                                                                DownloadRecovery::Water => {
                                                                    if ui.button("Open Site Finder").on_hover_text("Rerun the scan that requested water data, or reload the water layer for map requests.").clicked() {
                                                                        self.show_site_finder_window = true;
                                                                    }
                                                                }
                                                                _ => {
                                                                    ui.small("Restart the original operation.");
                                                                }
                                                            }
                                                        }
                                                        if ui.button("Dismiss")
                                                            .on_hover_text("Remove this item from the list")
                                                            .clicked() {
                                                            crate::engine::download_tracker::unregister_download(&dl.id);
                                                            if is_selected {
                                                                self.selected_download_id = None;
                                                                self.selected_download_bounds = None;
                                                            }
                                                        }
                                                    });
                                                } else if dl.status == DownloadStatus::Paused {
                                                    download_row::line(ui, egui::RichText::new("Paused").color(egui::Color32::from_rgb(230, 160, 30)));
                                                    download_row::line(ui, size_str);
                                                    if let Some(pct) = dl.percent_complete() {
                                                        ui.add(egui::ProgressBar::new(pct).desired_width(ui.available_width()).show_percentage());
                                                    }
                                                } else {
                                                    download_row::line(ui, size_str);
                                                    if let Some(pct) = dl.percent_complete() {
                                                        ui.add(egui::ProgressBar::new(pct).desired_width(ui.available_width()).show_percentage());
                                                    } else {
                                                        ui.spinner();
                                                    }
                                                }
                                            }
                                        });

                                        if let Some(uri) = &dl.uri {
                                            ui.add_space(2.0);
                                            ui.collapsing("URI", |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.hyperlink_to("🔗 Open link", uri)
                                                        .on_hover_text("Open download URI in default browser");
                                                    ui.add_space(8.0);
                                                    if ui
                                                        .add_enabled(self.clipboard_tasks.copy.is_none(), egui::Button::new("📋 Copy").small())
                                                        .on_hover_text("Copy full download URI to clipboard")
                                                        .clicked()
                                                    {
                                                        self.clipboard_tasks.copy(uri.clone(), ui.ctx());
                                                    }
                                                });
                                                let mut uri_text = uri.as_str();
                                                ui.add(
                                                    egui::TextEdit::multiline(&mut uri_text)
                                                        .font(egui::TextStyle::Monospace)
                                                        .desired_rows(1)
                                                        .desired_width(f32::INFINITY),
                                                );
                                            });
                                        }
                                    }).response
                                }).inner;

                                if is_selected {
                                    ui.painter().rect(
                                        response.rect,
                                        4.0,
                                        egui::Color32::TRANSPARENT,
                                        egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            }
                        }
                    });
                }));
            if !open {
                self.show_downloads_dialog = false;
                self.selected_download_id = None;
                self.selected_download_bounds = None;
            }
        }
    }

    fn retry_tracked_download(&self, download: &crate::engine::download_tracker::ActiveDownload) {
        use crate::engine::download_tracker::{DownloadControlState, DownloadRecovery};
        if self.terrain_manager.download_control_state() != DownloadControlState::Running {
            return;
        }
        match download.recovery {
            DownloadRecovery::Terrain(source) => self
                .terrain_manager
                .restart_download(download.bounds, source),
            DownloadRecovery::LandCover => {
                self.land_cover_manager.restart_download(download.bounds)
            }
            _ => {}
        }
    }

    pub(crate) fn show_gis_export_dialog(&mut self, ctx: &egui::Context) {
        // Polled before the visibility check so an export the user started and
        // then closed the dialog on still resolves rather than leaving the next
        // open looking like it is mid-run.
        if let Some(rx) = &self.gis_export_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.gis_export_status = Some(result);
                    self.gis_export_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.gis_export_status =
                        Some(Err("The export worker stopped unexpectedly.".into()));
                    self.gis_export_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint();
                }
            }
        }

        if !self.show_gis_export_dialog {
            return;
        }

        let export_running = self.gis_export_rx.is_some();
        let mut open = self.show_gis_export_dialog;
        let mut close_dialog = false;
        let mut start_export = false;

        window_layout::fit_to_contents(
            egui::Window::new("Export GIS Data")
            .open(&mut open)
            .collapsible(false)
            .default_width(480.0)
            .min_width(400.0),
            ctx,
        )
            .show(ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::GisExport);
                ui.label("Export coverage overlays and network topology into standard GIS formats.");
                ui.add_space(6.0);

                ui.group(|ui| {
                    ui.label(egui::RichText::new("Export Formats").strong());
                    ui.checkbox(&mut self.gis_export_options.export_kml, "KML (.kml)")
                        .on_hover_text("Export network nodes, links, and coverage hexes to Keyhole Markup Language (KML).");
                    ui.checkbox(&mut self.gis_export_options.export_kmz, "KMZ (.kmz)")
                        .on_hover_text("Export compressed Google Earth KMZ archive containing complete network overlay.");
                    ui.checkbox(&mut self.gis_export_options.export_geojson, "GeoJSON (.geojson)")
                        .on_hover_text("Export GeoJSON FeatureCollections for coverage polygons and network topology.");
                    ui.checkbox(&mut self.gis_export_options.export_geotiff, "GeoTIFF (.tif)")
                        .on_hover_text("Save calculated coverage as an image with its map position. Choose coverage colors or fade margin values for use in a GIS.");
                });

                if self.gis_export_options.export_geotiff {
                    ui.add_space(4.0);
                    ui.group(|ui| {
                        ui.label(egui::RichText::new("GeoTIFF Raster Mode").strong());
                        use crate::app::gis_export::GeoTiffRasterMode;
                        for mode in GeoTiffRasterMode::ALL {
                            let help = match mode {
                                GeoTiffRasterMode::ColorCategories => "Save the coverage colors so the layer looks like the RidgeCast map.",
                                GeoTiffRasterMode::SnrDb => "Save each cell's fade margin in decibels for analysis in a GIS.",
                                GeoTiffRasterMode::RxPowerDbm => "Writes NoData values. The coverage result stores fade margin and has no received power values.",
                            };
                            ui.radio_value(&mut self.gis_export_options.geotiff_mode, mode, mode.label())
                                .on_hover_text(help);
                        }
                    });
                }

                ui.add_space(4.0);
                ui.group(|ui| {
                    ui.label(egui::RichText::new("Contents").strong());
                    ui.checkbox(&mut self.gis_export_options.export_vector_layers, "Include Custom Vector Reference Layers")
                        .on_hover_text("Write the enabled custom vector overlays alongside the network, as a 'Vector Overlays' folder in KML/KMZ and a separate _layers.geojson file.");
                    ui.checkbox(&mut self.gis_export_options.selection_only, "Export Selected Nodes & Links Only")
                        .on_hover_text("Limit exported nodes and links to the current map selection. Links are kept only when both endpoints are selected. Coverage and vector layers are unaffected.");
                    if self.gis_export_options.selection_only {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} node(s) currently selected.",
                                self.selected_nodes.len()
                            ))
                            .weak(),
                        );
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Base Filename:");
                    ui.text_edit_singleline(&mut self.gis_export_options.base_filename)
                        .on_hover_text("Base filename prefix for generated GIS export files.");
                });

                ui.horizontal(|ui| {
                    ui.label("Output Directory:");
                    let path_str = self.gis_export_options.output_dir.display().to_string();
                    ui.label(egui::RichText::new(&path_str).monospace());
                    let folder_dialog = egui::Id::new("gis-export-folder");
                    if ui
                        .add_enabled(
                            !super::file_dialog::is_pending(ui.ctx(), folder_dialog),
                            egui::Button::new("Browse..."),
                        )
                        .on_hover_text("Select folder for exported GIS files")
                        .clicked()
                    {
                        super::file_dialog::request(ui.ctx(), folder_dialog, || {
                            rfd::FileDialog::new().pick_folder()
                        });
                    }
                    if let Some(Some(folder)) = super::file_dialog::take(ui.ctx(), folder_dialog) {
                        self.gis_export_options.output_dir = folder;
                    }

                });

                ui.add_space(10.0);
                let unavailable = if export_running {
                    Some("An export is already running.")
                } else {
                    self.gis_export_options.unavailable_reason(!self.coverage_cache.is_empty())
                };
                ui.horizontal(|ui| {
                    let export_button = ui
                        .add_enabled(unavailable.is_none(), egui::Button::new("Export"))
                        .on_hover_text("Generate selected GIS export files now")
                        .on_disabled_hover_text(unavailable.unwrap_or_default());
                    if export_button.clicked() {
                        start_export = true;
                    }
                    if ui.button("Close").on_hover_text("Close export dialog").clicked() {
                        close_dialog = true;
                    }
                    if export_running {
                        ui.spinner();
                        ui.label("Writing export files...");
                        if ui.button("Cancel export").on_hover_text("Stop the active export and discard its temporary files. Close only hides this dialog.").clicked() { self.gis_export_control.cancel(); }
                    }
                });

                if let Some(status) = &self.gis_export_status {
                    ui.add_space(6.0);
                    match status {
                        Ok(result) => {
                            ui.label(format!("Created {} export file(s).", result.created_files.len()));
                            if !result.skipped_formats.is_empty() {
                                ui.colored_label(ui.visuals().warn_fg_color, format!("Skipped {}.", result.skipped_formats.join(", ")));
                            }
                        }
                        Err(error) => {
                            ui.colored_label(ui.visuals().error_fg_color, format!("Export error: {error}"));
                        }
                    }
                }
            }));

        if start_export {
            self.start_gis_export();
        }

        if close_dialog {
            open = false;
        }
        self.show_gis_export_dialog = open;
    }

    /// Snapshot the project on the UI thread, sharing the coverage allocation
    /// until a worker materializes the export's owned raster and writes files.
    fn start_gis_export(&mut self) {
        let materialize = defer_gis_export_data(
            self.mesh.analysis_source_snapshot(),
            self.coverage_cache.clone(),
            self.vector_overlays.clone(),
            self.selected_nodes.clone(),
        );
        let opts = self.gis_export_options.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        self.gis_export_control = Default::default();
        let control = self.gis_export_control.clone();
        std::thread::spawn(move || {
            let data = materialize();
            let _ = tx.send(crate::app::gis_export::export_gis_data_cancellable(
                &data, &opts, &control,
            ));
        });

        self.gis_export_rx = Some(rx);
        self.gis_export_status = None;
    }
}

/// Capture shares the graph, system catalog, overlay geometry and coverage.
/// Node traversal, RF resolution, link copies and coverage copies run only
/// when the worker calls this task. A replaced coverage cache can be moved.
fn defer_gis_export_data(
    mesh: crate::graph::routing::MeshNetwork,
    coverage: std::sync::Arc<Vec<crate::jobs::HexCell>>,
    vector_overlays: Vec<crate::map::vector_layers::VectorOverlay>,
    selected_node_ids: std::collections::HashSet<crate::graph::models::NodeId>,
) -> impl FnOnce() -> crate::app::gis_export::GisExportData + Send {
    move || {
        use crate::app::gis_export::{GisExportData, NodeRfAttributes};
        let nodes: Vec<_> = mesh.nodes().cloned().collect();
        let node_rf = nodes
            .iter()
            .filter_map(|node| {
                mesh.resolve_node(node.id).map(|resolved| {
                    (
                        node.id,
                        NodeRfAttributes {
                            tx_power_dbm: resolved.tx_power_dbm,
                            antenna_gain_dbi: resolved.antenna_gain_dbi,
                            antenna_height_m: resolved.antenna_height_agl,
                        },
                    )
                })
            })
            .collect();
        let links = mesh.links().cloned().collect();
        let frequency_mhz = mesh.frequency_mhz;
        drop(mesh);
        GisExportData {
            nodes,
            links,
            coverage: std::sync::Arc::unwrap_or_clone(coverage),
            vector_overlays,
            selected_node_ids,
            node_rf,
            frequency_mhz,
        }
    }
}

#[cfg(test)]
mod gis_export_snapshot_tests {
    use super::defer_gis_export_data;
    use crate::graph::routing::MeshNetwork;
    use crate::jobs::HexCell;
    use std::sync::{Arc, mpsc};

    fn coverage() -> Arc<Vec<HexCell>> {
        Arc::new(vec![HexCell {
            polygon: vec![(47.0, -122.0), (47.1, -122.1)],
            color_rgba: (1, 2, 3, 255),
            snr_db: 7.0,
            unavailable_offline: false,
            best_unit: None,
        }])
    }

    #[test]
    fn coverage_copy_waits_for_worker_and_preserves_captured_raster() {
        let coverage = coverage();
        let task = defer_gis_export_data(
            MeshNetwork::new(),
            coverage.clone(),
            Vec::new(),
            Default::default(),
        );
        assert_eq!(
            Arc::strong_count(&coverage),
            2,
            "capture must share the raster"
        );
        let (release, held) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            held.recv().unwrap();
            task()
        });
        assert_eq!(
            Arc::strong_count(&coverage),
            2,
            "held worker must not copy coverage"
        );
        release.send(()).unwrap();
        let exported = worker.join().unwrap();
        assert_eq!(Arc::strong_count(&coverage), 1);
        assert_eq!(
            exported.coverage[0].polygon,
            [(47.0, -122.0), (47.1, -122.1)]
        );
        assert_ne!(
            exported.coverage[0].polygon.as_ptr(),
            coverage[0].polygon.as_ptr()
        );
    }

    #[test]
    fn replaced_cache_can_move_into_export_without_copying_polygons() {
        let coverage = coverage();
        let polygon = coverage[0].polygon.as_ptr() as usize;
        let task = defer_gis_export_data(
            MeshNetwork::new(),
            coverage.clone(),
            Vec::new(),
            Default::default(),
        );
        drop(coverage);
        let exported = std::thread::spawn(task).join().unwrap();
        assert_eq!(exported.coverage[0].polygon.as_ptr() as usize, polygon);
        assert_eq!(exported.coverage[0].snr_db, 7.0);
    }

    #[test]
    fn graph_and_rf_materialization_waits_for_worker_and_keeps_snapshot_values() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        for id in [1, 2] {
            mesh.add_node(NodeProfile {
                id,
                name: format!("Site {id}"),
                tx_power_dbm: Some(17.0),
                ..Default::default()
            });
        }
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 10.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let snapshot = mesh.analysis_source_snapshot();
        assert!(std::ptr::eq(
            mesh.get_node(1).unwrap(),
            snapshot.get_node(1).unwrap()
        ));
        let task = defer_gis_export_data(snapshot, coverage(), Vec::new(), [1].into());
        let (release, held) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            held.recv().unwrap();
            task()
        });
        assert_eq!(
            Arc::strong_count(&mesh.systems),
            2,
            "capture must retain shared graph inputs until worker materialization"
        );
        mesh.frequency_mhz = 433.0;
        let mut edited = mesh.get_node(1).unwrap().clone();
        edited.name = "Changed after capture".into();
        mesh.update_node(1, edited);
        release.send(()).unwrap();
        let exported = worker.join().unwrap();
        assert_eq!(
            exported
                .nodes
                .iter()
                .find(|node| node.id == 1)
                .unwrap()
                .name,
            "Site 1"
        );
        assert_eq!(exported.links.len(), 1);
        assert_eq!(exported.links[0].target_id, 2);
        assert_eq!(exported.node_rf[&1].tx_power_dbm, 17.0);
        assert_eq!(exported.frequency_mhz, 915.0);
        assert_eq!(exported.selected_node_ids, [1].into());
        assert_eq!(Arc::strong_count(&mesh.systems), 1);
    }
}

#[cfg(test)]
mod clipboard_task_tests {
    use super::*;

    #[test]
    fn coordinate_reply_cannot_overwrite_a_later_node_edit_or_editor_session() {
        let before = NodeProfile {
            id: 1,
            lat: 47.0,
            lon: -122.0,
            ..Default::default()
        };
        let request = ClipboardPasteRequest {
            epoch: 7,
            session: 3,
            before: before.clone(),
        };
        let editing = (1, before.clone(), before.clone());
        assert!(request.accepts(7, 3, Some(&editing), Some(&before)));
        let mut changed = before.clone();
        changed.lat = 48.0;
        let edited = (1, changed.clone(), changed.clone());
        assert!(!request.accepts(7, 3, Some(&edited), Some(&changed)));
        assert!(!request.accepts(7, 3, Some(&editing), Some(&changed)));
        assert!(!request.accepts(7, 4, Some(&editing), Some(&before)));
        assert!(!request.accepts(8, 3, Some(&editing), Some(&before)));
        assert!(!request.accepts(7, 3, None, Some(&before)));
    }

    #[test]
    fn clipboard_work_runs_on_a_worker_and_delivers_errors_without_waiting() {
        let caller = std::thread::current().id();
        let ctx = egui::Context::default();
        let (release, held) = std::sync::mpsc::channel();
        let reply = clipboard_worker(&ctx, move || {
            assert_ne!(caller, std::thread::current().id());
            held.recv().unwrap();
            Err::<(), _>("clipboard unavailable".to_owned())
        });
        let mut tasks = ClipboardTasks {
            copy: Some(reply),
            ..Default::default()
        };
        assert!(tasks.poll_copy().is_none());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(result) = tasks.poll_copy() {
                assert_eq!(result.unwrap_err(), "clipboard unavailable");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(tasks.copy.is_none());
    }
}

#[cfg(test)]
mod azimuth_target_cache_tests {
    use super::AzimuthTargetCache;
    use crate::app::network_document::NetworkDocumentState;
    use crate::graph::{models::NodeProfile, routing::MeshNetwork};
    use eframe::egui;
    use std::sync::Arc;

    fn wait_for_choices(
        cache: &mut AzimuthTargetCache,
        mesh: &MeshNetwork,
        document: &NetworkDocumentState,
        exclude: Option<u32>,
        ctx: &egui::Context,
    ) -> Arc<super::AzimuthTargets> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(choices) = cache.frame(mesh, document, exclude, ctx) {
                return choices;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "target worker did not finish"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn warm_target_choices_share_results_and_live_node_edits_invalidate_them() {
        let mut mesh = MeshNetwork::new();
        for (id, name) in [(1, "Zulu"), (2, "alpha"), (3, "Bravo")] {
            mesh.add_node(NodeProfile {
                id,
                name: name.into(),
                ..Default::default()
            });
        }
        let document = NetworkDocumentState::default();
        let ctx = egui::Context::default();
        let mut cache = AzimuthTargetCache::default();
        let first = wait_for_choices(&mut cache, &mesh, &document, Some(1), &ctx);
        assert_eq!(first.as_ref(), &[(2, "alpha".into()), (3, "Bravo".into())]);
        for _ in 0..10 {
            assert!(Arc::ptr_eq(
                &first,
                &cache.frame(&mesh, &document, Some(1), &ctx).unwrap()
            ));
        }
        // The system editor's different exclusion cannot cancel the node list.
        let all = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        assert_eq!(all.len(), 3);
        assert!(Arc::ptr_eq(
            &first,
            &cache.frame(&mesh, &document, Some(1), &ctx).unwrap()
        ));
        let mut edited = mesh.get_node(3).unwrap().clone();
        edited.name = "Aardvark".into();
        mesh.update_node(3, edited);
        assert!(cache.frame(&mesh, &document, Some(1), &ctx).is_none());
        let changed = wait_for_choices(&mut cache, &mesh, &document, Some(1), &ctx);
        assert_eq!(changed[0], (3, "Aardvark".into()));
        assert!(!Arc::ptr_eq(&first, &changed));
    }

    #[test]
    fn document_revision_and_replacement_invalidate_same_topology_target_choices() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Original".into(),
            ..Default::default()
        });
        let mut document = NetworkDocumentState::default();
        let ctx = egui::Context::default();
        let mut cache = AzimuthTargetCache::default();
        let first = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        document.revision = document.revision.wrapping_add(1);
        assert!(cache.frame(&mesh, &document, None, &ctx).is_none());
        let revised = wait_for_choices(&mut cache, &mesh, &document, None, &ctx);
        assert!(!Arc::ptr_eq(&first, &revised));
        let mut replacement = MeshNetwork::new();
        replacement.add_node(NodeProfile {
            id: 1,
            name: "Replacement".into(),
            ..Default::default()
        });
        assert_eq!(replacement.topology_revision(), mesh.topology_revision());
        assert!(cache.frame(&replacement, &document, None, &ctx).is_none());
        let replaced = wait_for_choices(&mut cache, &replacement, &document, None, &ctx);
        assert_eq!(replaced[0], (1, "Replacement".into()));
        document.epoch = document.epoch.wrapping_add(1);
        assert!(cache.frame(&replacement, &document, None, &ctx).is_none());
    }
}

#[cfg(test)]
mod beam_plot_tests {
    use super::{EndBeam, ProfileFrame, TX_BEAM_COLOR, path_elevation_angle_deg};
    use crate::graph::models::{NodeProfile, SystemProfile};

    fn frame(path_length_m: f64, flatten: bool) -> ProfileFrame {
        ProfileFrame {
            path_length_m,
            flatten,
        }
    }

    fn end_beam(tilt_deg: f64, tx_elev_m: f64, rx_elev_m: f64, distance_m: f64) -> EndBeam {
        let system = SystemProfile {
            antenna_gain_dbi: 15.0,
            antenna_directional: true,
            antenna_azimuth_deg: 90.0,
            antenna_front_to_back_db: 25.0,
            ..SystemProfile::default()
        };
        let profile = NodeProfile {
            id: 1,
            antenna_elevation_deg: tilt_deg,
            ..NodeProfile::default()
        }
        .resolve(Some(&system));
        EndBeam {
            name: String::from("Test"),
            role: "TX",
            beam: profile.beam(),
            apex: [0.0, tx_elev_m],
            path_bearing_deg: 90.0,
            path_elevation_deg: path_elevation_angle_deg(rx_elev_m - tx_elev_m, distance_m),
            color: TX_BEAM_COLOR,
        }
    }

    #[test]
    fn a_ray_aimed_at_the_far_end_lands_on_it_in_either_frame() {
        // Whichever half of the picture is bent, a ray aimed at the far antenna
        // has to arrive at it. That is the check that the two frames agree.
        let (distance_m, tx_elev_m, rx_elev_m) = (30_000.0, 600.0, 1_100.0);
        let end = end_beam(0.0, tx_elev_m, rx_elev_m, distance_m);
        let slope = end.plot_slope(end.path_elevation_deg, distance_m);

        for flatten in [false, true] {
            let landing = end.edge_point(slope, distance_m, frame(distance_m, flatten));
            assert!((landing[0] - distance_m).abs() < 1e-6);
            assert!(
                (landing[1] - rx_elev_m).abs() < 0.5,
                "flatten={flatten} landed at {} rather than {rx_elev_m}",
                landing[1]
            );
        }
    }

    #[test]
    fn flattening_moves_the_curvature_from_the_ground_onto_the_ray() {
        let distance_m = 40_000.0;
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let midpoint = distance_m / 2.0;
        let bulge = curved.bulge_m(midpoint);

        // The bow is real: 40 km of standard refraction is a little over 23 m.
        assert!((bulge - 23.5).abs() < 0.5, "unexpected bulge {bulge}");

        // Curved draws the ground high and the ray true; flat does the reverse,
        // and the gap between ground and ray is the same in both.
        assert_eq!(flat.terrain_y(midpoint, 500.0), 500.0);
        assert!((curved.terrain_y(midpoint, 500.0) - (500.0 + bulge)).abs() < 1e-9);
        assert_eq!(curved.ray_y(midpoint, 900.0), 900.0);
        assert!((flat.ray_y(midpoint, 900.0) - (900.0 - bulge)).abs() < 1e-9);
        let clearance = |f: ProfileFrame| f.ray_y(midpoint, 900.0) - f.terrain_y(midpoint, 500.0);
        assert!((clearance(curved) - clearance(flat)).abs() < 1e-9);

        // Both frames pin the endpoints, where the chord meets the ground.
        for f in [curved, flat] {
            assert_eq!(f.bulge_m(0.0), 0.0);
            assert!(f.bulge_m(distance_m).abs() < 1e-9);
        }
    }

    #[test]
    fn a_flattened_beam_edge_bows_below_its_straight_one() {
        let distance_m = 40_000.0;
        let end = end_beam(0.0, 700.0, 700.0, distance_m);
        let slope = end.plot_slope(0.0, distance_m);
        let midpoint = distance_m / 2.0;
        let curved = end.edge_point(slope, midpoint, frame(distance_m, false));
        let flat = end.edge_point(slope, midpoint, frame(distance_m, true));
        assert!((curved[1] - flat[1] - frame(distance_m, false).bulge_m(midpoint)).abs() < 1e-9);

        // A level ray over level ground still climbs away from the ground it
        // left, because the ground is what curves away underneath it.
        assert!(flat[1] > 700.0);
    }

    #[test]
    fn distances_are_measured_in_what_the_eye_sees() {
        use super::PixelScale;

        // A profile draws the two axes at wildly different scales, so a hit test
        // in data units would be far too eager vertically and far too fussy
        // horizontally. These are the screenshot's own scales.
        let scale = PixelScale {
            x: 1000.0 / 20_000.0,
            y: 520.0 / 1_110.0,
        };
        let segment = [[0.0, 500.0], [10_000.0, 500.0]];

        // Ten meters up is nearly five points; ten meters along is half a point.
        assert!(
            (scale.distance_to_segment_px([5_000.0, 510.0], segment[0], segment[1]) - 4.68).abs()
                < 0.01
        );
        assert!((scale.distance_px([0.0, 500.0], [10.0, 500.0]) - 0.5).abs() < 1e-9);

        // Past either end it measures to the endpoint, not to the infinite line.
        let beyond = scale.distance_to_segment_px([12_000.0, 500.0], segment[0], segment[1]);
        assert!((beyond - 100.0).abs() < 1e-6, "got {beyond}");

        // A polyline with no segment in it has no distance to report.
        assert_eq!(scale.distance_to_polyline_px([0.0, 0.0], &[]), None);
        assert_eq!(
            scale.distance_to_polyline_px([0.0, 0.0], &[[1.0, 1.0]]),
            None
        );
    }

    #[test]
    fn beam_runs_span_the_visible_stretch_of_the_path() {
        use super::beam_part_runs;

        // The beam is sampled across whatever is on screen, so its edges reach
        // the sides of the view instead of stopping somewhere inside it.
        let distance_m = 20_000.0;
        let end = end_beam(0.0, 830.0, 190.0, distance_m);
        let frame = frame(distance_m, false);

        for window in [(0.0, distance_m), (12_000.0, 16_000.0)] {
            let runs = beam_part_runs(&end, frame, window);
            assert_eq!(runs.len(), 3, "an upper edge, a lower edge and a boresight");
            for (_, run) in &runs {
                assert!((run[0][0] - window.0).abs() < 1e-6);
                assert!((run[run.len() - 1][0] - window.1).abs() < 1e-6);
            }
        }

        // Panned off the end of the path entirely, there is nothing to draw.
        assert!(beam_part_runs(&end, frame, (25_000.0, 25_000.0)).is_empty());
    }

    #[test]
    fn the_painted_beam_follows_the_earth_flattening_toggle() {
        use super::beam_part_runs;

        // The painter draws whatever this returns, so the toggle has to reach
        // through here rather than only through the helper underneath it.
        let distance_m = 20_000.0;
        let end = end_beam(0.0, 830.0, 190.0, distance_m);
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let window = (0.0, distance_m);

        let curved_runs = beam_part_runs(&end, curved, window);
        let flat_runs = beam_part_runs(&end, flat, window);
        assert_eq!(curved_runs.len(), flat_runs.len());

        for ((curved_part, curved_run), (flat_part, flat_run)) in
            curved_runs.iter().zip(flat_runs.iter())
        {
            assert_eq!(curved_part, flat_part);
            for (bowed, straight) in flat_run.iter().zip(curved_run.iter()) {
                assert!((bowed[0] - straight[0]).abs() < 1e-9);
                // Flattening drops every drawn ray by the bulge it took out of
                // the ground, and by exactly that.
                let bulge = curved.bulge_m(straight[0]);
                assert!(
                    (straight[1] - bowed[1] - bulge).abs() < 1e-9,
                    "at {} m the two frames differ by {}, not {bulge}",
                    straight[0],
                    straight[1] - bowed[1]
                );
            }

            // Both frames pin the ends of the path, which is why the fan can be
            // anchored at the antenna without caring which view is on.
            let last = curved_run.len() - 1;
            assert!((curved_run[0][1] - flat_run[0][1]).abs() < 1e-9);
            assert!((curved_run[last][1] - flat_run[last][1]).abs() < 1e-9);
        }

        // Mid-path the gap is the real bulge: 20 km is a little under six meters.
        let midpoint_bulge = curved.bulge_m(distance_m / 2.0);
        assert!(
            (midpoint_bulge - 5.89).abs() < 0.05,
            "unexpected bulge {midpoint_bulge}"
        );
    }

    #[test]
    fn the_sea_level_baseline_is_the_curvature_made_visible() {
        use super::sea_level_run;

        // 65 km is the path from the screenshot that prompted this line.
        let distance_m = 65_192.7;
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let window = (0.0, distance_m);

        // Bowed, sea level is the bulge itself: nothing at the antennas, and
        // a little over sixty meters up in the middle.
        let bowed = sea_level_run(curved, window);
        assert!(bowed.len() > 2);
        assert!(bowed[0][1].abs() < 1e-9);
        assert!(bowed[bowed.len() - 1][1].abs() < 1e-9);
        let peak = bowed
            .iter()
            .map(|point| point[1])
            .fold(f64::NEG_INFINITY, f64::max);
        assert!((peak - 62.6).abs() < 0.5, "unexpected peak {peak}");

        // Flattened it is the straight line it looks like on a map, and the
        // gap between the two views is exactly the bulge at every sample.
        let straight = sea_level_run(flat, window);
        assert_eq!(straight.len(), bowed.len());
        for (level, arched) in straight.iter().zip(bowed.iter()) {
            assert_eq!(level[1], 0.0);
            assert!((arched[1] - curved.bulge_m(arched[0])).abs() < 1e-9);
        }

        // Panned off the path there is no baseline to draw.
        assert!(sea_level_run(curved, (0.0, 0.0)).is_empty());
    }

    #[test]
    fn the_pointer_names_the_part_of_the_beam_it_is_over() {
        use super::{BeamHover, BeamPart, PixelScale, beam_hover_at};

        let distance_m = 20_000.0;
        let ends = [
            end_beam(0.0, 830.0, 190.0, distance_m),
            EndBeam {
                apex: [distance_m, 190.0],
                role: "RX",
                ..end_beam(0.0, 190.0, 830.0, distance_m)
            },
        ];
        let frame = frame(distance_m, false);
        let whole_path = (0.0, distance_m);
        let scale = PixelScale {
            x: 1000.0 / 20_000.0,
            y: 520.0 / 1_110.0,
        };
        let hover =
            |x: f64, y: f64, window: (f64, f64)| beam_hover_at(&ends, [x, y], frame, window, scale);

        // Sitting on the transmit boresight names it, and identifies the end.
        let boresight_y = 830.0 + ends[0].plot_slope(0.0, distance_m) * 5_000.0;
        match hover(5_000.0, boresight_y, whole_path) {
            Some(BeamHover::Part(end, BeamPart::Boresight)) => assert_eq!(end.role, "TX"),
            other => panic!("expected the TX boresight, got {:?}", other.is_some()),
        }

        // The upper edge is named where it runs, well clear of the boresight.
        let half = ends[0].beam.elevation_beamwidth_deg.unwrap() / 2.0;
        let upper_slope = ends[0].plot_slope(half, distance_m);
        assert!(matches!(
            hover(1_000.0, 830.0 + upper_slope * 1_000.0, whole_path),
            Some(BeamHover::Part(_, BeamPart::UpperEdge))
        ));

        // Close to the antenna the fan is what the pointer is over, and it wins
        // over the boresight it is drawn on top of.
        assert!(matches!(
            hover(400.0, 830.0, whole_path),
            Some(BeamHover::Fan(_))
        ));

        // Well clear of everything, nothing is named, so the land-cover readout
        // underneath still gets its turn.
        assert!(hover(10_000.0, 300.0, whole_path).is_none());

        // Zoomed elsewhere, the same spot on the edge is off screen and is not
        // named, because it is not drawn there either.
        assert!(hover(1_000.0, 830.0 + upper_slope * 1_000.0, (12_000.0, 16_000.0)).is_none());
    }

    #[test]
    fn tilt_moves_the_beam_off_the_far_end() {
        let (distance_m, tx_elev_m, rx_elev_m) = (20_000.0, 500.0, 520.0);
        let level = end_beam(0.0, tx_elev_m, rx_elev_m, distance_m);
        let width = level
            .beam
            .elevation_beamwidth_deg
            .expect("15 dBi implies an elevation beam");

        // A near-level path sits inside a level beam, and tilting the antenna
        // past the beam's own half-width throws it out.
        assert!(level.beam.covers_elevation(level.path_elevation_deg));
        let tilted = end_beam(-(width / 2.0) - 1.0, tx_elev_m, rx_elev_m, distance_m);
        assert!(!tilted.beam.covers_elevation(tilted.path_elevation_deg));

        // Tilting down lowers where the beam's edges are drawn.
        assert!(
            tilted.plot_slope(tilted.beam.tilt_deg, distance_m)
                < level.plot_slope(level.beam.tilt_deg, distance_m)
        );
    }

    #[test]
    fn the_path_elevation_angle_dips_with_distance() {
        // Level antennas look down at each other over a curved Earth, and more
        // so the further apart they are.
        let near = path_elevation_angle_deg(0.0, 10_000.0);
        let far = path_elevation_angle_deg(0.0, 100_000.0);
        assert!(near < 0.0 && far < near);
        assert!((far + 0.337).abs() < 0.01, "unexpected dip {far}");

        // Rise dominates once there is any: 500 m over 10 km is a steep climb.
        assert!((path_elevation_angle_deg(500.0, 10_000.0) - 2.83).abs() < 0.05);
        assert_eq!(path_elevation_angle_deg(100.0, 0.0), 0.0);
    }
}

#[cfg(test)]
mod node_menu_label_tests {
    use super::{ClutterPlotSample, cache_name_fragment, clutter_plot_bands, node_action_label};

    fn clutter_sample(x: f64, base: f64, clutter: f64, class_value: u8) -> ClutterPlotSample {
        ClutterPlotSample {
            x,
            base,
            clutter,
            class_value,
        }
    }

    #[test]
    fn shoreline_clutter_bands_never_raise_open_water_above_terrain() {
        let water_to_forest = clutter_plot_bands(
            clutter_sample(0.0, 100.0, 0.0, 11),
            clutter_sample(10.0, 104.0, 20.0, 41),
        );
        assert_eq!(water_to_forest.len(), 1);
        assert_eq!(water_to_forest[0].class_value, 41);
        assert_eq!(water_to_forest[0].points[0], [5.0, 102.0]);
        assert_eq!(water_to_forest[0].points[1], [5.0, 122.0]);

        let forest_to_water = clutter_plot_bands(
            clutter_sample(0.0, 104.0, 20.0, 41),
            clutter_sample(10.0, 100.0, 0.0, 11),
        );
        assert_eq!(forest_to_water.len(), 1);
        assert_eq!(forest_to_water[0].class_value, 41);
        assert_eq!(forest_to_water[0].points[2], [5.0, 122.0]);
        assert_eq!(forest_to_water[0].points[3], [5.0, 102.0]);

        assert!(
            water_to_forest
                .iter()
                .chain(&forest_to_water)
                .all(|band| band.class_value != 11),
            "zero-height water must not produce a filled clutter polygon"
        );
    }

    #[test]
    fn one_class_keeps_a_continuous_clutter_surface() {
        let forest = clutter_plot_bands(
            clutter_sample(0.0, 100.0, 15.0, 41),
            clutter_sample(10.0, 104.0, 20.0, 41),
        );
        assert_eq!(forest.len(), 1);
        assert_eq!(forest[0].points[1], [0.0, 115.0]);
        assert_eq!(forest[0].points[2], [10.0, 124.0]);
    }

    #[test]
    fn one_node_keeps_the_singular_wording() {
        assert_eq!(
            node_action_label("Edit", 1, Some("Ridge Top")),
            "Edit Node Ridge Top"
        );
        assert_eq!(
            node_action_label("Delete", 1, Some("Ridge Top")),
            "Delete Node Ridge Top"
        );
        // Actions that never named the node, and unnamed nodes, stay generic.
        assert_eq!(node_action_label("Disable", 1, None), "Disable Node");
        assert_eq!(node_action_label("Hide", 1, Some("")), "Hide Node");
    }

    #[test]
    fn several_nodes_are_counted_and_pluralized() {
        assert_eq!(node_action_label("Disable", 5, None), "Disable 5 nodes");
        assert_eq!(node_action_label("Delete", 7, None), "Delete 7 nodes");
        // The count wins over a node name once there is more than one.
        assert_eq!(
            node_action_label("Edit", 2, Some("Ridge Top")),
            "Edit 2 nodes"
        );
    }

    /// A node source URL is user-supplied and travels in a shared
    /// `node_sources.json`, and its host used to be dropped into the cache path
    /// with only `:` replaced. The fetched body is written to that path, so a
    /// separator surviving the filter put attacker-chosen JSON outside the
    /// cache directory.
    #[test]
    fn a_node_source_cache_name_can_never_contain_a_path_separator() {
        for hostile in [
            "http://../../evil/",
            r"http://..\..\evil/",
            "http://a/b/../../../evil",
            "https://host:8080/x",
            "http://../",
            "https://../..",
            "not-a-url",
            "",
        ] {
            let fragment = cache_name_fragment(hostile);
            assert!(
                !fragment.contains('/')
                    && !fragment.contains('\\')
                    && !fragment.contains(':')
                    && fragment != ".."
                    && fragment != ".",
                "{hostile:?} produced {fragment:?}"
            );
            assert!(
                std::path::Path::new(&fragment).components().count() <= 1,
                "{hostile:?} produced a multi-component name {fragment:?}"
            );
        }

        // The readable case still reads well.
        assert_eq!(
            cache_name_fragment("https://letsmesh.org/api"),
            "letsmesh.org"
        );
        assert_eq!(cache_name_fragment("https://host:8080/x"), "host_8080");
    }

    #[test]
    fn node_context_menu_hides_independent_paths_in_basic_mode() {
        use crate::app::InterfaceLevel;
        use crate::app::test_frame::RunTestFrame;

        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            name: "Alpha".into(),
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            name: "Bravo".into(),
            ..Default::default()
        });

        let render_menu = |level: InterfaceLevel, access: super::NodeMenuAccess| -> Vec<String> {
            let ctx = egui::Context::default();
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                super::super::interface_level::with_level(level, || {
                    super::node_context_menu_items(ui, &mesh, &[1, 2], access);
                });
            });
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect()
        };

        let local = super::NodeMenuAccess {
            edit_nodes: true,
            edit_catalog: true,
        };
        let basic_labels = render_menu(InterfaceLevel::Basic, local);
        assert!(basic_labels.iter().any(|l| l == "Edit 2 nodes"));
        assert!(basic_labels.iter().any(|l| l == "Delete 2 nodes"));
        assert!(!basic_labels.iter().any(|l| l == "Show Independent Paths"));

        let adv_labels = render_menu(InterfaceLevel::Advanced, local);
        assert!(adv_labels.iter().any(|l| l == "Show Independent Paths"));

        let view_only = render_menu(
            InterfaceLevel::Advanced,
            super::NodeMenuAccess {
                edit_nodes: false,
                edit_catalog: false,
            },
        );
        assert!(view_only.iter().any(|l| l == "View-only network"));
        assert!(view_only.iter().any(|l| l == "Show Independent Paths"));
    }
}
