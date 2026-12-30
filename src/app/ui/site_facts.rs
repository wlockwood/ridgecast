//! A reusable "which facts about a site should this show?" configuration.
//!
//! Several places want to print a short dossier on a node — the coverage
//! image's legend today, and anything else that needs a caption for a site
//! later. Each of them wants the same list of candidate facts, the same labels,
//! the same tooltips, and the same formatting of a resolved profile into a line
//! of text. Keeping one table of facts here means a new field is described
//! once rather than re-spelled (and re-rounded) per caller.
//!
//! A fact is rendered from a [`ResolvedNodeProfile`], so system inheritance and
//! azimuth locks are already applied. Facts that have nothing to say for a
//! given node (an azimuth on an omni, a range override that was never set)
//! return `None` and are left out rather than printed empty.

use std::collections::BTreeSet;

use eframe::egui;

use crate::app::units::UnitSystem;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};
use crate::graph::routing::MeshNetwork;

/// Which group a fact belongs to, so the picker can lay them out in columns
/// instead of one long list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SiteFactGroup {
    Identity,
    Radio,
    Antenna,
}

impl SiteFactGroup {
    pub(crate) const ALL: [Self; 3] = [Self::Identity, Self::Radio, Self::Antenna];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Identity => "Identity",
            Self::Radio => "Radio",
            Self::Antenna => "Antenna",
        }
    }
}

/// One line that can appear in a site's caption.
///
/// The site's own name is deliberately not a variant: every caller draws it as
/// the heading, so making it optional here would only let a caption be
/// anonymous.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum SiteFact {
    SystemName,
    NodeType,
    Coordinates,
    GroupMembership,
    TxPower,
    Eirp,
    RxSensitivity,
    SystemLoss,
    CoverageRange,
    AntennaGain,
    HeightMeters,
    HeightFeet,
    HeightReference,
    AntennaDirection,
    Beamwidth,
    Tilt,
    FrontToBack,
}

impl SiteFact {
    /// Every fact, in the order captions print them.
    pub(crate) const ALL: [Self; 17] = [
        Self::SystemName,
        Self::NodeType,
        Self::Coordinates,
        Self::GroupMembership,
        Self::TxPower,
        Self::Eirp,
        Self::RxSensitivity,
        Self::SystemLoss,
        Self::CoverageRange,
        Self::AntennaGain,
        Self::HeightMeters,
        Self::HeightFeet,
        Self::HeightReference,
        Self::AntennaDirection,
        Self::Beamwidth,
        Self::Tilt,
        Self::FrontToBack,
    ];

    /// What the picker's checkbox says.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::SystemName => "System name",
            Self::NodeType => "Site type",
            Self::Coordinates => "Coordinates",
            Self::GroupMembership => "Group membership",
            Self::TxPower => "TX power",
            Self::Eirp => "EIRP",
            Self::RxSensitivity => "RX sensitivity",
            Self::SystemLoss => "System loss",
            Self::CoverageRange => "Coverage range",
            Self::AntennaGain => "Antenna gain",
            Self::HeightMeters => "Antenna height (m)",
            Self::HeightFeet => "Antenna height (ft)",
            Self::HeightReference => "Height reference",
            Self::AntennaDirection => "Antenna direction",
            Self::Beamwidth => "Beamwidth",
            Self::Tilt => "Antenna tilt",
            Self::FrontToBack => "Front-to-back ratio",
        }
    }

    pub(crate) const fn hover(self) -> &'static str {
        match self {
            Self::SystemName => {
                "Name of the system profile the site inherits from. Omitted for a site that has no system."
            }
            Self::NodeType => "Repeater, User, or Marker.",
            Self::Coordinates => "Latitude and longitude in decimal degrees, to five places.",
            Self::GroupMembership => "The names of the node groups this site belongs to.",
            Self::TxPower => "Transmit power in dBm, with the equivalent in watts or milliwatts.",
            Self::Eirp => {
                "Transmit power plus antenna gain minus system loss, along the boresight."
            }
            Self::RxSensitivity => {
                "The receiver's rated sensitivity for its stated settings, in dBm. The modeled noise-floor margin is not a decoding guarantee."
            }
            Self::SystemLoss => "Feed line, connector, and duplexer losses.",
            Self::CoverageRange => {
                "The site's own coverage radius. Omitted for a site that uses the app-wide default."
            }
            Self::AntennaGain => "Boresight antenna gain in dBi.",
            Self::HeightMeters => "Antenna height in meters, above the site's height reference.",
            Self::HeightFeet => "The same height in feet.",
            Self::HeightReference => {
                "Whether height is above the selected terrain elevation (AGL) or the modeled surface (AGS). Surface height can use LiDAR or land cover; some terrain sources include trees or buildings."
            }
            Self::AntennaDirection => {
                "Boresight heading in degrees true, or \"Omnidirectional\". Names the locked target when the azimuth follows another site."
            }
            Self::Beamwidth => {
                "The -3 dB azimuth and elevation widths implied by the gain and front-to-back ratio."
            }
            Self::Tilt => "Mechanical or electrical tilt. Negative points below the horizon.",
            Self::FrontToBack => {
                "How far the gain drops from the boresight to directly behind the antenna. Omitted on an omni."
            }
        }
    }

    pub(crate) const fn group(self) -> SiteFactGroup {
        match self {
            Self::SystemName | Self::NodeType | Self::Coordinates | Self::GroupMembership => {
                SiteFactGroup::Identity
            }
            Self::TxPower
            | Self::Eirp
            | Self::RxSensitivity
            | Self::SystemLoss
            | Self::CoverageRange => SiteFactGroup::Radio,
            Self::AntennaGain
            | Self::HeightMeters
            | Self::HeightFeet
            | Self::HeightReference
            | Self::AntennaDirection
            | Self::Beamwidth
            | Self::Tilt
            | Self::FrontToBack => SiteFactGroup::Antenna,
        }
    }

    /// The caption line for this fact, or `None` when the node has nothing to
    /// say for it.
    pub(crate) fn render(
        self,
        node: &NodeProfile,
        resolved: &ResolvedNodeProfile,
        mesh: &MeshNetwork,
        units: crate::app::units::UnitSystem,
    ) -> Option<String> {
        match self {
            Self::SystemName => {
                let system = node
                    .system_id
                    .as_deref()
                    .and_then(|id| mesh.get_system(id))?;
                let name = system.name.trim();
                (!name.is_empty()).then(|| name.to_string())
            }
            Self::NodeType => Some(resolved.node_type.label().to_string()),
            Self::Coordinates => Some(format!("{:.5}, {:.5}", resolved.lat, resolved.lon)),
            Self::GroupMembership => {
                let mut names: Vec<_> = node
                    .groups
                    .iter()
                    .filter_map(|id| mesh.get_group(id))
                    .map(|group| group.name.trim())
                    .filter(|name| !name.is_empty())
                    .collect();
                names.sort_by_cached_key(|&name| (name.to_lowercase(), name));
                names.dedup();
                (!names.is_empty()).then(|| format!("Groups: {}", names.join(", ")))
            }
            Self::TxPower => Some(format!(
                "TX: {:.0} dBm / {}",
                resolved.tx_power_dbm,
                format_power(resolved.tx_power_dbm)
            )),
            Self::Eirp => Some(format!(
                "EIRP: {:.1} dBm / {}",
                resolved.eirp(),
                format_power(resolved.eirp())
            )),
            Self::RxSensitivity => Some(format!("RX sens: {:.1} dBm", resolved.rx_sensitivity_dbm)),
            Self::SystemLoss => Some(format!("Loss: {:.1} dB", resolved.system_loss_db)),
            Self::CoverageRange => {
                let range_m = resolved.coverage_range_m?;
                Some(format!("Range: {}", units.distance(range_m)))
            }
            Self::AntennaGain => Some(format!("Gain: {:.1} dBi", resolved.antenna_gain_dbi)),
            Self::HeightMeters => Some(format!(
                "Height: {:.0} m ({:.0} ft) {}",
                resolved.antenna_height_agl,
                resolved.antenna_height_agl * FEET_PER_METER,
                resolved.antenna_height_reference.suffix()
            )),
            Self::HeightFeet => Some(format!(
                "Height: {:.0} ft ({:.0} m) {}",
                resolved.antenna_height_agl * FEET_PER_METER,
                resolved.antenna_height_agl,
                resolved.antenna_height_reference.suffix()
            )),
            Self::HeightReference => Some(resolved.antenna_height_reference.label().to_string()),
            Self::AntennaDirection => {
                if !resolved.antenna_directional {
                    return Some("Omnidirectional".to_string());
                }
                // A locked azimuth is more useful as the name it is aimed at
                // than as the bearing that name currently works out to.
                let target = resolved
                    .antenna_azimuth_target_id
                    .and_then(|id| mesh.get_node(id))
                    .map(NodeProfile::active_name);
                Some(match target {
                    Some(name) => {
                        format!("Aim: {:.0}\u{b0}T at {name}", resolved.antenna_azimuth_deg)
                    }
                    None => format!("Aim: {:.0}\u{b0}T", resolved.antenna_azimuth_deg),
                })
            }
            Self::Beamwidth => {
                let beam = resolved.beam();
                if !beam.directional {
                    return None;
                }
                Some(match beam.elevation_beamwidth_deg {
                    Some(elevation) => format!(
                        "Beam: {:.0}\u{b0} x {:.0}\u{b0}",
                        beam.azimuth_beamwidth_deg, elevation
                    ),
                    None => format!("Beam: {:.0}\u{b0} az", beam.azimuth_beamwidth_deg),
                })
            }
            Self::Tilt => Some(format!("Tilt: {:.1}\u{b0}", resolved.antenna_elevation_deg)),
            Self::FrontToBack => resolved
                .antenna_directional
                .then(|| format!("F/B: {:.0} dB", resolved.antenna_front_to_back_db)),
        }
    }
}

const FEET_PER_METER: f64 = 3.28084;

/// Renders a dBm figure as the watts or milliwatts an operator would recognise.
fn format_power(dbm: f64) -> String {
    let milliwatts = 10f64.powf(dbm / 10.0);
    if milliwatts >= 1000.0 {
        format!("{:.2} W", milliwatts / 1000.0)
    } else if milliwatts >= 10.0 {
        format!("{milliwatts:.0} mW")
    } else {
        format!("{milliwatts:.2} mW")
    }
}

/// Which facts a caption should carry.
///
/// Stored as a list of the chosen facts (not a hash set), so a caller can persist it later
/// without hash ordering leaking into the file, and so a fact added here is off for existing
/// callers. Print order always comes from [`SiteFact::ALL`], never from this list's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SiteFactSelection {
    chosen: Vec<SiteFact>,
}

impl SiteFactSelection {
    pub(crate) fn defaults_for(units: UnitSystem) -> Self {
        Self {
            chosen: vec![
                SiteFact::SystemName,
                SiteFact::TxPower,
                SiteFact::AntennaGain,
                if units.prefers_feet() {
                    SiteFact::HeightFeet
                } else {
                    SiteFact::HeightMeters
                },
            ],
        }
    }

    /// A selection with nothing chosen.
    pub(crate) fn empty() -> Self {
        Self { chosen: Vec::new() }
    }

    /// Every fact, for the picker's "All" button.
    pub(crate) fn all() -> Self {
        Self {
            chosen: SiteFact::ALL.to_vec(),
        }
    }

    pub(crate) fn contains(&self, fact: SiteFact) -> bool {
        self.chosen.contains(&fact)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chosen.is_empty()
    }

    /// Adds or removes `fact`; idempotent in both directions.
    pub(crate) fn set(&mut self, fact: SiteFact, on: bool) {
        match (
            on,
            self.chosen.iter().position(|&existing| existing == fact),
        ) {
            (true, None) => self.chosen.push(fact),
            (false, Some(index)) => {
                self.chosen.remove(index);
            }
            _ => {}
        }
    }

    /// The chosen facts in [`SiteFact::ALL`] order, so a caption reads the same
    /// way no matter which order the boxes were ticked in.
    pub(crate) fn ordered(&self) -> impl Iterator<Item = SiteFact> + '_ {
        SiteFact::ALL
            .into_iter()
            .filter(|fact| self.chosen.contains(fact))
    }

    /// The caption lines for one node: its name, then each chosen fact that has
    /// something to say.
    pub(crate) fn caption(
        &self,
        node: &NodeProfile,
        resolved: &ResolvedNodeProfile,
        mesh: &MeshNetwork,
        units: crate::app::units::UnitSystem,
    ) -> Vec<String> {
        std::iter::once(node.active_name())
            .chain(
                self.ordered()
                    .filter_map(|fact| fact.render(node, resolved, mesh, units)),
            )
            .collect()
    }
}

/// Draws the grouped checkboxes that edit a [`SiteFactSelection`].
///
/// A widget rather than a window of its own: every caller so far already has a
/// dialog to put it in, and a second floating window for four checkboxes would
/// be more chrome than configuration.
pub(crate) fn picker(
    ui: &mut egui::Ui,
    custom: &mut Option<SiteFactSelection>,
    units: UnitSystem,
    available_attributes: &BTreeSet<&str>,
    selected_attributes: &mut BTreeSet<String>,
) {
    let mut customized = custom.is_some();
    let mut selection = custom
        .take()
        .unwrap_or_else(|| SiteFactSelection::defaults_for(units));
    ui.horizontal(|ui| {
        if ui
            .button("All")
            .on_hover_text(
                "Select every built-in field. Choose custom attributes individually below.",
            )
            .clicked()
        {
            selection = SiteFactSelection::all();
            customized = true;
        }
        if ui
            .button("None")
            .on_hover_text("Untick every fact below, leaving just the site name.")
            .clicked()
        {
            selection = SiteFactSelection::empty();
            selected_attributes.clear();
            customized = true;
        }
        if ui
            .button("Reset")
            .on_hover_text("Restore the default fields and clear custom attribute selections.")
            .clicked()
        {
            selection = SiteFactSelection::defaults_for(units);
            selected_attributes.clear();
            customized = false;
        }
    });
    ui.horizontal_top(|ui| {
        for group in SiteFactGroup::ALL {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(group.label()).strong());
                for fact in SiteFact::ALL.into_iter().filter(|f| f.group() == group) {
                    let mut on = selection.contains(fact);
                    if ui
                        .checkbox(&mut on, fact.label())
                        .on_hover_text(fact.hover())
                        .changed()
                    {
                        selection.set(fact, on);
                        customized = true;
                    }
                }
            });
            ui.add_space(12.0);
        }
    });
    if !available_attributes.is_empty() {
        let count = available_attributes
            .iter()
            .filter(|&&key| selected_attributes.contains(key))
            .count();
        egui::CollapsingHeader::new(format!("Custom attributes ({count} selected)"))
            .id_salt("coverage_export_custom_attributes")
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(150.0)
                    .show(ui, |ui| {
                        for &key in available_attributes {
                            let mut on = selected_attributes.contains(key);
                            if ui
                                .checkbox(&mut on, key)
                                .on_hover_text(
                                    "Include this attribute for sites that have a value.",
                                )
                                .changed()
                            {
                                if on {
                                    selected_attributes.insert(key.to_owned());
                                } else {
                                    selected_attributes.remove(key);
                                }
                            }
                        }
                    });
            })
            .header_response
            .on_hover_text("Choose which custom fields to include for the sites being captioned.");
    }
    *custom = customized.then_some(selection);
}

pub(crate) fn attribute_lines<'a>(
    node: &'a NodeProfile,
    selected: &'a BTreeSet<String>,
) -> impl Iterator<Item = String> + 'a {
    selected.iter().filter_map(|key| {
        let value = node.attributes.get(key)?;
        (!value.trim().is_empty()).then(|| format!("{key}: {value}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::{HeightReference, NodeType, SystemProfile};

    #[test]
    fn group_membership_is_optional_and_renders_display_names() {
        let (mut mesh, mut node) = mesh_with_node();
        let field = SiteFact::GroupMembership;
        assert!(!SiteFactSelection::defaults_for(UnitSystem::Metric).contains(field));
        assert!(SiteFactSelection::all().contains(field));
        let mut selection = SiteFactSelection::empty();
        selection.set(field, true);
        let resolved = mesh.resolve_node(node.id).unwrap();
        assert_eq!(
            selection.caption(&node, &resolved, &mesh, UnitSystem::Metric),
            ["Robinson"]
        );
        for (id, name) in [("a-basin", "Valley District"), ("z-ridge", "Alpine Sites")] {
            mesh.add_group(crate::graph::models::NodeGroup {
                id: id.into(),
                name: name.into(),
                color: None,
            });
            node.add_group(id);
        }
        node.add_group("missing-group");
        assert_eq!(
            selection.caption(&node, &resolved, &mesh, UnitSystem::Metric),
            ["Robinson", "Groups: Alpine Sites, Valley District"]
        );
    }

    #[test]
    fn custom_attribute_lines_use_only_selected_nonempty_values() {
        let mut node = NodeProfile::default();
        node.attributes.extend([
            ("Call sign".into(), "007-A".into()),
            ("Contact".into(), "Not selected".into()),
            ("Notes".into(), "  ".into()),
        ]);
        let selected = BTreeSet::from(["Call sign".into(), "Notes".into(), "Missing".into()]);
        assert_eq!(
            attribute_lines(&node, &selected).collect::<Vec<_>>(),
            ["Call sign: 007-A"]
        );
    }

    fn mesh_with_node() -> (MeshNetwork, NodeProfile) {
        let mut mesh = MeshNetwork::new();
        mesh.add_system(SystemProfile {
            id: "sys".to_string(),
            name: "SystemName".to_string(),
            tx_power_dbm: 22.0,
            antenna_gain_dbi: 2.0,
            antenna_height_agl: 6.0,
            ..default_system()
        });
        let node = NodeProfile {
            planning_origin: None,
            id: 1,
            name: "Robinson".to_string(),
            lat: 46.98,
            lon: -120.53,
            node_type: NodeType::Repeater,
            system_id: Some("sys".to_string()),
            ..NodeProfile::default()
        };
        mesh.add_node(node.clone());
        (mesh, node)
    }

    fn default_system() -> SystemProfile {
        SystemProfile {
            repeater: None,
            calibration: None,
            lora: None,
            antenna_vertical_response: None,
            antenna_pattern: None,
            id: String::new(),
            name: String::new(),
            tx_power_dbm: 20.0,
            rx_sensitivity_dbm: -100.0,
            receiver_noise_figure_db: None,
            noise_equivalent_bandwidth_hz:
                crate::graph::models::default_noise_equivalent_bandwidth_hz(),
            equipment_configuration_id: String::new(),
            antenna_gain_dbi: 0.0,
            antenna_height_agl: 10.0,
            antenna_height_reference: HeightReference::Ground,
            system_loss_db: 0.0,
            antenna_directional: false,
            antenna_azimuth_deg: 0.0,
            antenna_azimuth_target_id: None,
            antenna_front_to_back_db: 20.0,
        }
    }

    /// The caption in the feature request: name, system, power, gain, height.
    #[test]
    fn the_default_selection_reproduces_the_requested_caption() {
        let (mesh, node) = mesh_with_node();
        let resolved = mesh.resolve_node(node.id).expect("the node was added");
        let lines = SiteFactSelection::defaults_for(UnitSystem::Metric).caption(
            &node,
            &resolved,
            &mesh,
            crate::app::units::UnitSystem::Metric,
        );
        assert_eq!(
            lines,
            vec![
                "Robinson".to_string(),
                "SystemName".to_string(),
                "TX: 22 dBm / 158 mW".to_string(),
                "Gain: 2.0 dBi".to_string(),
                "Height: 6 m (20 ft) AGL".to_string(),
            ]
        );
    }

    #[test]
    fn default_height_field_matches_display_units() {
        for (units, chosen, unchosen) in [
            (
                UnitSystem::Metric,
                SiteFact::HeightMeters,
                SiteFact::HeightFeet,
            ),
            (
                UnitSystem::UsCustomary,
                SiteFact::HeightFeet,
                SiteFact::HeightMeters,
            ),
        ] {
            let defaults = SiteFactSelection::defaults_for(units);
            assert!(defaults.contains(chosen));
            assert!(!defaults.contains(unchosen));
        }
    }

    /// Ticking the boxes out of order must not shuffle the caption.
    #[test]
    fn facts_print_in_a_fixed_order() {
        let (mesh, node) = mesh_with_node();
        let resolved = mesh.resolve_node(node.id).expect("the node was added");
        let mut selection = SiteFactSelection::empty();
        selection.set(SiteFact::HeightFeet, true);
        selection.set(SiteFact::TxPower, true);
        selection.set(SiteFact::NodeType, true);
        let lines = selection.caption(
            &node,
            &resolved,
            &mesh,
            crate::app::units::UnitSystem::Metric,
        );
        assert_eq!(
            lines,
            vec![
                "Robinson".to_string(),
                "Repeater".to_string(),
                "TX: 22 dBm / 158 mW".to_string(),
                "Height: 20 ft (6 m) AGL".to_string(),
            ]
        );
    }

    /// An omni has no azimuth, beamwidth, or front-to-back worth printing, and
    /// a line reading "F/B: 20 dB" on one would be actively misleading.
    #[test]
    fn facts_that_do_not_apply_are_left_out() {
        let (mesh, node) = mesh_with_node();
        let resolved = mesh.resolve_node(node.id).expect("the node was added");
        let mut selection = SiteFactSelection::empty();
        for fact in [
            SiteFact::AntennaDirection,
            SiteFact::Beamwidth,
            SiteFact::FrontToBack,
            SiteFact::CoverageRange,
        ] {
            selection.set(fact, true);
        }
        let lines = selection.caption(
            &node,
            &resolved,
            &mesh,
            crate::app::units::UnitSystem::Metric,
        );
        assert_eq!(
            lines,
            vec!["Robinson".to_string(), "Omnidirectional".to_string()]
        );
    }

    #[test]
    fn power_reads_in_the_unit_an_operator_expects() {
        assert_eq!(format_power(30.0), "1.00 W");
        assert_eq!(format_power(22.0), "158 mW");
        assert_eq!(format_power(0.0), "1.00 mW");
    }

    /// Unticking must remove the fact, not merely stop re-adding it.
    #[test]
    fn clearing_a_fact_removes_it() {
        let mut selection = SiteFactSelection::defaults_for(UnitSystem::Metric);
        assert!(selection.contains(SiteFact::TxPower));
        selection.set(SiteFact::TxPower, false);
        assert!(!selection.contains(SiteFact::TxPower));
        selection.set(SiteFact::TxPower, false);
        assert!(!selection.contains(SiteFact::TxPower));
    }
}
