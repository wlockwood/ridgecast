use super::{
    DIRECTIONAL_TOOLTIP, MIXED_VALUE_HINT, PUBLISHER_ONLY_CATALOG, TILT_TOOLTIP, node_groups,
};
use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::graph::models::NodeProfile;
use eframe::egui;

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
    /// Stored in kilometers for this edit form.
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
            if node.node_type == crate::graph::models::NodeType::Marker {
                node.radio.site = None;
            }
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
        crate::app::ui::enabled_group(ui,armed,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Unticked clears the override so the system value is used.");
            if field.override_on {
                crate::app::ui::numeric_field(
                    ui,
                    label,
                    crate::app::ui::drag_value(&mut field.value)
                        .range(range)
                        .speed(step)
                        .max_decimals(3)
                        .update_while_editing(false),
                    tooltip,
                );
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
        crate::app::ui::enabled_group(ui,field.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Clear the override to inherit the system height.");
            if field.override_on {
                crate::app::units::height_input(
                    ui,
                    units,
                    &mut field.value,
                    1.0..=crate::app::units::MAX_ANTENNA_HEIGHT_M,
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
/// kilometers (matching `BulkNodeEdit::coverage_range_km`); the field works in meters.
fn bulk_distance_override_row(
    ui: &mut egui::Ui,
    field: &mut BulkOverride,
    units: crate::app::units::UnitSystem,
) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut field.apply, "Apply")
            .on_hover_text("Include coverage range when you apply this bulk edit.");
        crate::app::ui::enabled_group(ui,field.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
            ui.checkbox(&mut field.override_on, "Override")
                .on_hover_text("Clear the override to inherit the global coverage range.");
            if field.override_on {
                let mut meters = field.value * 1000.0;
                if crate::app::units::distance_input(
                    ui,
                    units,
                    &mut meters,
                    crate::app::units::COVERAGE_RANGE_M,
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
    /// Editor for a multi-node selection.
    ///
    /// Every row is gated by its own "Apply" checkbox, which is the difference
    /// between "set all of them to this" and "leave this alone". Nothing is
    /// written to the mesh until the user presses Apply, and the whole batch
    /// lands as a single [`NetworkCommand::MultipleNodesEdited`].
    pub fn show_bulk_edit_nodes_window(&mut self, ui: &mut egui::Ui) -> Option<egui::Rect> {
        if !self.can_edit_shared_nodes() {
            self.node_edit.bulk_editing_nodes = None;
            return None;
        }
        let edit_catalog = self.can_edit_shared_catalog();
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::BulkNodeEditor),
            || {
                let advanced =
                    crate::app::ui::interface_level::shows(crate::app::InterfaceLevel::Advanced);
                let mut state = self.node_edit.bulk_editing_nodes.take()?;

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
                        self.guides.node_guide.reopen(Some(guide_button.id));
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
                    crate::app::ui::enabled_group(ui,state.enabled.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                    crate::app::ui::enabled_group(ui,state.hidden.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                    crate::app::ui::enabled_group(ui,state.node_type.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
                        ui.label("Node Role:");
                        egui::ComboBox::from_id_salt("bulk_node_type_combo")
                            .selected_text(state.node_type.value.label())
                            .show_ui(ui, |ui| {
                                for role in crate::graph::models::NodeType::ALL {
                                    ui.selectable_value(
                                        &mut state.node_type.value,
                                        role.clone(),
                                        role.label(),
                                    ).on_hover_text(role.help());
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
                    crate::app::ui::enabled_group(ui,state.system_id.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                    crate::app::ui::rf_settings::TX_POWER_DBM,
                    1.0,
                    "Transmitter output power in decibels relative to one milliwatt (dBm).",
                );
                if advanced {
                    bulk_override_row(
                        ui,
                        &mut state.rx_sensitivity_dbm,
                        "RX Sensitivity (dBm)",
                        crate::app::ui::rf_settings::RX_SENSITIVITY_DBM,
                        1.0,
                        "The receiver's rated sensitivity in dBm for its stated radio settings. RidgeCast's noise-floor margin does not automatically use this as a pass/fail threshold; check the required decoding margin too.",
                    );
                }
                bulk_override_row(
                    ui,
                    &mut state.antenna_gain_dbi,
                    "Antenna Gain (dBi)",
                    crate::app::ui::rf_settings::ANTENNA_GAIN_DBI,
                    1.0,
                    "Peak antenna gain in isotropic decibels (dBi).",
                );
                bulk_height_override_row(ui, &mut state.antenna_height_agl, self.unit_system);
                if advanced {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.antenna_height_reference.apply, "Apply")
                        .on_hover_text("Include the height reference when you apply this bulk edit.");
                    crate::app::ui::enabled_group(ui,state.antenna_height_reference.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                                ).on_hover_text("Use the height reference from each assigned system.");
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
                            .on_hover_text("Choose whether heights are measured from the selected terrain elevation or a modeled or surveyed surface, or inherit the radio system's reference.");
                    });
                });
                bulk_override_row(
                    ui,
                    &mut state.system_loss_db,
                    "System Loss (dB)",
                    crate::app::ui::rf_settings::SYSTEM_LOSS_DB,
                    0.5,
                    "Feedline, connector, and insertion losses between transmitter and antenna in decibels.",
                );

                ui.separator();

                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.antenna_directional.apply, "Apply")
                        .on_hover_text("Include the antenna pattern when you apply this bulk edit.");
                    crate::app::ui::enabled_group(ui,state.antenna_directional.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                                ).on_hover_text("Use the pattern choice from each assigned system.");
                                ui.selectable_value(
                                    &mut state.antenna_directional.value,
                                    Some(false),
                                    "Omnidirectional",
                                ).on_hover_text("Use the same horizontal gain in every direction.");
                                ui.selectable_value(
                                    &mut state.antenna_directional.value,
                                    Some(true),
                                    "Directional",
                                ).on_hover_text("Apply the antenna direction and beam pattern to each selected radio.");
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
                    crate::app::ui::enabled_group(ui,state.antenna_elevation_deg.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
                        crate::app::ui::numeric_field(
                            ui,
                            "Antenna tilt",
                            crate::app::ui::number_input(&mut state.antenna_elevation_deg.value, -90.0..=90.0, 0.5, "°"),
                            TILT_TOOLTIP,
                        );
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
                    crate::app::ui::enabled_group(ui,state.coverage_resolution_m.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
                        crate::app::units::height_input(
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
                    crate::app::ui::enabled_group(ui,state.coverage_angular_resolution_deg.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
                        crate::app::ui::numeric_field(
                            ui,
                            "Angular step",
                            crate::app::ui::number_input(&mut state.coverage_angular_resolution_deg.value, 0.1..=5.0, 0.1, "°"),
                            "Angular step between radial rays for Radial Sweep coverage mode.",
                        );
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
                    crate::app::ui::enabled_group(ui,state.range_circles.apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                        super::node_editor::edit_range_circle_distances(ui, self.unit_system, cfg);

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
                                crate::app::ui::numeric_field(
                                    ui,
                                    "Text Size",
                                    crate::app::ui::drag_value(&mut cfg.text_size)
                                        .range(8.0..=32.0)
                                        .speed(1.0)
                                        .suffix(" pt")
                                        .update_while_editing(false),
                                    "Font size in points for viewport distance readouts.",
                                );
                            }
                        });

                        ui.horizontal(|ui| {
                            crate::app::ui::numeric_field(
                                    ui,
                                    "Line Weight",
                                    crate::app::ui::drag_value(&mut cfg.line_width)
                                        .range(0.5..=10.0)
                                        .speed(0.5)
                                        .suffix(" px")
                                        .update_while_editing(false),
                                    "Stroke width of the range circle lines in pixels.",
                                );

                            crate::app::ui::numeric_field(
                                    ui,
                                    "Outline Weight",
                                    crate::app::ui::drag_value(&mut cfg.outline_width)
                                        .range(0.0..=10.0)
                                        .speed(0.5)
                                        .suffix(" px")
                                        .update_while_editing(false),
                                    "Stroke width of the contrasting outline in pixels. Set to 0 to disable.",
                                );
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
                    crate::app::ui::enabled_group(ui,state.groups_apply,"Tick Apply for this row to edit it. Leaving it off preserves the existing values on every selected node.", |ui| {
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
                            false,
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
                                self.groups.show_node_groups_window = true;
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
                self.node_edit.bulk_editing_nodes = Some(state);
                window_rect
            },
        )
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
            self.groups.new_group_color_draft = self.mesh.next_default_group_color();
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
}
