use crate::app::NodeIconView;
use crate::app::graph_colors::GraphColorFrame;
use crate::app::hop_distance::HopFrame;
use crate::app::units::UnitSystem;
use crate::engine::site_finder::SiteScoreBreakdown;
use crate::graph::connectivity::{ConnectivityScores, HARMONIC_HOP_BANDS};
use crate::graph::models::{NodeId, NodeProfile, NodeType, ShortnameSettings};
use crate::graph::routing::MeshNetwork;
use crate::jobs::CoverageMergeMode;
use eframe::egui;

use super::detail_rows::{row, section};

pub(super) fn identity(
    ui: &mut egui::Ui,
    mesh: &MeshNetwork,
    node: &NodeProfile,
    shortnames: &ShortnameSettings,
    units: UnitSystem,
    default_range_m: f64,
) {
    let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
    ui.strong(node.active_name());
    if advanced {
        row(ui, "Shortname", node.short_string(shortnames));
    }
    let status = if node.enabled { "Enabled" } else { "Disabled" };
    row(ui, "Type", node.node_type.label());
    row(ui, "Status", status);
    row(ui, "Latitude", format!("{:.5}", node.lat));
    row(ui, "Longitude", format!("{:.5}", node.lon));
    if !node.groups.is_empty() {
        let names: Vec<String> = node
            .groups
            .iter()
            .map(|gid| {
                mesh.get_group(gid)
                    .map(|g| g.name.clone())
                    .unwrap_or_else(|| gid.clone())
            })
            .collect();
        row(ui, "Groups", names.join(", "));
    }
    if advanced && !node.attributes.is_empty() {
        section(ui, "Custom attributes");
        const MAX_TOOLTIP_ATTRIBUTES: usize = 4;
        const MAX_VALUE_CHARS: usize = 48;
        for (name, value) in node.attributes.iter().take(MAX_TOOLTIP_ATTRIBUTES) {
            let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
            let preview = if collapsed.is_empty() {
                "(empty)".to_string()
            } else if collapsed.chars().count() > MAX_VALUE_CHARS {
                let prefix: String = collapsed.chars().take(MAX_VALUE_CHARS).collect();
                format!("{prefix}…")
            } else {
                collapsed
            };
            row(ui, name, preview);
        }
        let extra = node.attributes.len().saturating_sub(MAX_TOOLTIP_ATTRIBUTES);
        if extra > 0 {
            ui.small(format!(
                "… and {} more attribute{}",
                extra,
                if extra == 1 { "" } else { "s" }
            ));
        }
    }

    section(ui, "Radio settings");
    if node.node_type == NodeType::Marker {
        row(ui, "Radio system", "None (marker)");
        return;
    }
    let system_name = match node.system_id.as_deref() {
        Some(id) => mesh.get_system(id).map_or_else(
            || format!("Default RF settings (missing profile {id})"),
            |system| match (system.name.trim(), id.trim()) {
                ("", "") => "Unnamed profile".into(),
                ("", id) => id.into(),
                (name, _) => name.into(),
            },
        ),
        None => "Default RF settings".into(),
    };
    row(ui, "Radio system", system_name);
    if let Some(radio) = mesh.resolve_node(node.id) {
        row(ui, "Frequency", format!("{:.3} MHz", mesh.frequency_mhz));
        row(ui, "TX power", format!("{:.1} dBm", radio.tx_power_dbm));
        if advanced {
            row(
                ui,
                "RX sensitivity",
                format!("{:.1} dBm", radio.rx_sensitivity_dbm),
            );
        }
        let mut height = units.height(radio.antenna_height_agl);
        if advanced {
            height.push(' ');
            height.push_str(radio.antenna_height_reference.suffix());
        }
        row(ui, "Antenna height", height);
        row(
            ui,
            "Antenna gain",
            format!("{:.1} dBi", radio.antenna_gain_dbi),
        );
        if advanced {
            row(ui, "System loss", format!("{:.1} dB", radio.system_loss_db));
            row(
                ui,
                "Coverage range",
                units.distance(radio.coverage_range_m.unwrap_or(default_range_m)),
            );
        }
    }
}

fn node_name(mesh: &MeshNetwork, node: NodeId) -> String {
    mesh.get_node(node)
        .map_or_else(|| format!("Node {node}"), NodeProfile::active_name)
}

pub(super) fn connectivity_health(
    ui: &mut egui::Ui,
    mesh: &MeshNetwork,
    node: NodeId,
    frame: &GraphColorFrame,
    threshold_db: f64,
) {
    section(ui, "Connectivity Health");
    if let Some((source, details)) = frame.reliability(node) {
        row(
            ui,
            "Modeled reliability",
            format!("{:.1}%", 100.0 * details.probability),
        );
        row(ui, "Source", node_name(mesh, source));
        if details.routes[0].is_none() {
            ui.label("No usable route");
        }
        for (index, route) in details.routes.iter().flatten().enumerate() {
            row(
                ui,
                &format!("Route {}", index + 1),
                format!(
                    "{} · {:.1}% modeled success",
                    hop_count(route.hops),
                    100.0 * route.probability
                ),
            );
        }
        ui.small("Estimates use predicted link margins along each route. Real-world delivery can differ.");
    } else if let Some((count, links)) = frame.link_count(node) {
        row(ui, "Viable links", count.to_string());
        row(ui, "Incoming", links.incoming.to_string());
        row(ui, "Outgoing", links.outgoing.to_string());
        if links.self_links > 0 {
            row(ui, "Self-links", links.self_links.to_string());
        }
        ui.small(format!("Directed links ≥ {threshold_db:.1} dB"));
    } else {
        ui.label(if frame.pending() {
            "Updating score…"
        } else {
            "Score unavailable"
        });
    }
}

fn hop_count(hops: usize) -> String {
    let unit = if hops == 1 { "hop" } else { "hops" };
    format!("{hops} {unit}")
}

pub(super) fn harmonic_connectivity(
    ui: &mut egui::Ui,
    scores: Option<&ConnectivityScores>,
    node: NodeId,
) {
    section(ui, "Harmonic Connectivity");
    let Some(scores) = scores else {
        ui.label("Updating score…");
        return;
    };
    let Some((score, bands)) = scores
        .nodes
        .get(&node)
        .zip(scores.node_hop_bands.get(&node))
    else {
        ui.label("Score unavailable");
        return;
    };
    row(ui, "Score", format!("{score:.3}"));
    if *score == 0.0 {
        ui.label("No reachable radios");
    }
    for (index, band) in bands.iter().enumerate().filter(|(_, band)| band.count > 0) {
        let hops = index + 1;
        let label = if hops == HARMONIC_HOP_BANDS {
            format!("{hops}+ hops")
        } else {
            hop_count(hops)
        };
        row(
            ui,
            &label,
            format!("{} reachable · +{:.3}", band.count, band.contribution),
        );
    }
    ui.small("Each reachable radio contributes 1 ÷ its shortest two-way hop count.");
}

pub(super) fn hop_distance(
    ui: &mut egui::Ui,
    mesh: &MeshNetwork,
    frame: &HopFrame,
    node: NodeId,
    threshold_db: f64,
) {
    section(ui, "Hop Distance");
    let Some(source) = frame.source() else {
        ui.label("Select one source node");
        return;
    };
    let distances = frame.distances();
    let distance = if node == source {
        "0 hops (source)".into()
    } else if let Some(hops) = distances.and_then(|result| result.hops.get(&node)) {
        hop_count(*hops)
    } else if frame.pending() {
        "Updating…".into()
    } else {
        "Unreachable".into()
    };
    row(ui, "Distance", distance);
    row(ui, "Source", node_name(mesh, source));
    if let Some(result) = distances
        && let Some(predecessor) = result.predecessors.get(&node)
    {
        if *predecessor == source {
            row(ui, "Path", "Direct from the source");
        } else {
            row(
                ui,
                "Path",
                format!(
                    "{} to {} + 1 final hop",
                    hop_count(result.hops[predecessor]),
                    node_name(mesh, *predecessor)
                ),
            );
        }
    }
    ui.small(format!(
        "Shortest directed path using links ≥ {threshold_db:.1} dB"
    ));
}

pub(super) fn site_score(
    ui: &mut egui::Ui,
    view: NodeIconView,
    score: Option<&SiteScoreBreakdown>,
    rank: Option<(usize, usize)>,
) {
    let title = match view {
        NodeIconView::SiteFinderVisible => "Site Score (Visible Nodes)",
        NodeIconView::SiteFinderPopulation => "Site Score (Population Weighted)",
        _ => "Site Score (All Nodes)",
    };
    section(ui, title);
    let Some(score) = score else {
        ui.label("Updating score…");
        return;
    };
    let Some(calculation) = score.calculation else {
        ui.label("Score unavailable");
        return;
    };
    row(ui, "Score", format!("{:.3}", score.score));
    if let Some((place, total)) = rank {
        row(ui, "Rank", format!("{place} of {total} scored nodes"));
    }
    let has_population = calculation.population.is_some();
    if view.is_population() && !has_population {
        ui.small("Population unavailable · geographic score shown");
    }
    let grades = [
        ("Good", score.count_good, 1.0),
        ("Fair", score.count_fair, 0.5),
        ("Marginal", score.count_marg, 0.1),
    ];
    let geographic_scale = if has_population { 0.001 } else { 1.0 };
    let columns = if has_population { 4.0 } else { 3.0 };
    let spacing = ui.spacing().item_spacing.x;
    let column_width = (ui.available_width() + spacing) / columns - spacing;
    egui::Grid::new("node-score-components")
        .min_col_width(0.0)
        .max_col_width(column_width.max(1.0))
        .striped(true)
        .show(ui, |ui| {
            for column in [
                "Grade",
                "Samples",
                if has_population {
                    "Geog. × 0.001"
                } else {
                    "Geographic"
                },
            ] {
                ui.strong(column);
            }
            if has_population {
                ui.strong("Population");
            }
            ui.end_row();
            for (index, (label, count, weight)) in grades.into_iter().enumerate() {
                ui.label(label);
                ui.label(count.to_string());
                ui.label(format!(
                    "{:+.3}",
                    calculation.weighted_samples[index] * weight * geographic_scale
                ));
                if let Some(values) = calculation.population {
                    ui.label(format!("{:+.3}", values[index] * weight));
                }
                ui.end_row();
            }
            ui.label("Unserved");
            ui.label(score.count_none.to_string());
            ui.label(format!(
                "{:+.3}",
                -0.1 * f64::from(score.count_none) * geographic_scale
            ));
            if has_population {
                ui.label("—");
            }
            ui.end_row();
        });
    if score.count_unavailable > 0 {
        ui.small(format!(
            "{} unavailable samples contribute 0.",
            score.count_unavailable
        ));
    }
    ui.small("Grades use the fade-margin thresholds for the calculation. Good, fair and marginal weights are 1, 0.5 and 0.1; geographic terms include water and shoreline weights.");
}

pub(super) fn coverage_owner(
    ui: &mut egui::Ui,
    mode: CoverageMergeMode,
    assigned: bool,
    provisional: bool,
) {
    let (title, rule) = if mode == CoverageMergeMode::UniqueCoverage {
        (
            "Unique Coverage",
            "Shows cells served by the selected radio with no qualifying backup.",
        )
    } else {
        (
            "Best Serving Site",
            "Colors identify the best qualifying serving radio per cell.",
        )
    };
    section(ui, title);
    let status = if assigned {
        "Assigned"
    } else if provisional {
        "Provisional"
    } else {
        "Unassigned"
    };
    row(ui, "Owner color", status);
    ui.small(rule);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use crate::graph::models::SystemProfile;
    use crate::jobs::SiteScoreCalculation;

    #[test]
    fn site_score_tooltip_renders_identity_before_current_score_and_its_contributions() {
        let mut mesh = MeshNetwork::new();
        let system = SystemProfile {
            id: "test-system".into(),
            name: "Hill Radio".into(),
            tx_power_dbm: 30.0,
            ..Default::default()
        };
        let node = NodeProfile {
            id: 1,
            name: "East Mountain".into(),
            shortname: Some("EMtn".into()),
            lat: 47.0,
            lon: -121.0,
            system_id: Some(system.id.clone()),
            ..Default::default()
        };
        mesh.add_system(system);
        mesh.add_node(node.clone());
        let context = egui::Context::default();
        let calculation = SiteScoreCalculation {
            weighted_samples: [10.0, 2.0, 1.0],
            population: Some([200.0, 40.0, 5.0]),
            ..Default::default()
        };
        let score = SiteScoreBreakdown {
            score: calculation.raw_score(2) as f32,
            count_good: 12,
            count_fair: 2,
            count_marg: 1,
            count_none: 2,
            calculation: Some(calculation),
            ..Default::default()
        };
        let output = context.run_test_frame(egui::RawInput::default(), |ui| {
            super::super::detail_rows::layout(ui, 320.0);
            identity(
                ui,
                &mesh,
                &node,
                &ShortnameSettings::default(),
                UnitSystem::Metric,
                1_000.0,
            );
            site_score(
                ui,
                NodeIconView::SiteFinderPopulation,
                Some(&score),
                Some((1, 3)),
            );
        });
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        let title = text
            .iter()
            .position(|line| *line == "Site Score (Population Weighted)")
            .unwrap();
        assert!(text[..title].contains(&"East Mountain"));
        let value_x = |value: &str| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == value => Some(text.pos.x),
                _ => None,
            })
        };
        let column = value_x("EMtn").expect("shortname rendered as a value");
        assert_eq!(value_x("Hill Radio"), Some(column));
        assert_eq!(value_x("30.0 dBm"), Some(column));
        assert!(text[..title].contains(&"Shortname"));
        assert!(text[..title].contains(&"Radio system"));
        assert!(text[..title].contains(&"TX power"));
        assert!(text[title..].contains(&"220.511"));
        assert!(text[title..].contains(&"1 of 3 scored nodes"));
        assert!(text[title..].contains(&"Geog. × 0.001"));
        assert!(text[title..].contains(&"+200.000"));
        assert!(text[title..].contains(&"+20.000"));
    }

    #[test]
    fn identity_tooltip_renders_custom_attributes_with_cap_including_markers() {
        let mut mesh = MeshNetwork::new();
        let mut node = NodeProfile {
            id: 1,
            name: "Water Tank".into(),
            lat: 47.0,
            lon: -121.0,
            node_type: NodeType::Marker,
            ..Default::default()
        };
        node.attributes
            .insert("A_Contact".into(), "Morgan Lee".into());
        node.attributes.insert("B_Code".into(), "0012".into());
        node.attributes
            .insert("C_Gate".into(), "Lockbox\n4421".into());
        node.attributes.insert(
            "D_Notes".into(),
            "Very long access description that exceeds forty-eight characters easily".into(),
        );
        node.attributes
            .insert("E_Extra".into(), "Hidden behind cap".into());
        mesh.add_node(node.clone());

        let context = egui::Context::default();
        let output = context.run_test_frame(egui::RawInput::default(), |ui| {
            identity(
                ui,
                &mesh,
                &node,
                &ShortnameSettings::default(),
                UnitSystem::Metric,
                1_000.0,
            );
        });
        let text: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        let has_row = |label, value| text.windows(2).any(|pair| pair == [label, value]);
        assert!(has_row("A_Contact", "Morgan Lee"));
        assert!(has_row("B_Code", "0012"));
        assert!(has_row("C_Gate", "Lockbox 4421"));
        assert!(
            text.windows(2)
                .any(|pair| pair[0] == "D_Notes" && pair[1].ends_with('…'))
        );
        assert!(!text.iter().any(|line| line == "E_Extra"));
        assert!(text.iter().any(|line| line == "… and 1 more attribute"));
        assert!(has_row("Radio system", "None (marker)"));
    }

    #[test]
    fn identity_tooltip_respects_basic_and_advanced_interface_levels() {
        let mut mesh = MeshNetwork::new();
        let system = SystemProfile {
            id: "hill_radio".into(),
            name: "Hill Radio".into(),
            tx_power_dbm: 30.0,
            rx_sensitivity_dbm: -110.0,
            antenna_gain_dbi: 6.0,
            antenna_height_agl: 15.0,
            system_loss_db: 1.5,
            ..Default::default()
        };
        mesh.add_system(system);
        mesh.add_group(crate::graph::models::NodeGroup {
            id: "core".into(),
            name: "Core".into(),
            color: None,
        });
        let mut node = NodeProfile {
            id: 1,
            name: "East Mountain".into(),
            shortname: Some("EMtn".into()),
            lat: 47.0,
            lon: -121.0,
            system_id: Some("hill_radio".into()),
            groups: vec!["core".into()],
            ..Default::default()
        };
        node.attributes.insert("Access".into(), "Gate 12".into());
        mesh.add_node(node.clone());

        let render_identity = |level: crate::app::InterfaceLevel| -> Vec<String> {
            let context = egui::Context::default();
            let output = context.run_test_frame(egui::RawInput::default(), |ui| {
                super::super::interface_level::with_level(level, || {
                    identity(
                        ui,
                        &mesh,
                        &node,
                        &ShortnameSettings::default(),
                        UnitSystem::Metric,
                        25_000.0,
                    );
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

        let basic_text = render_identity(crate::app::InterfaceLevel::Basic);
        assert!(basic_text.iter().any(|line| line == "East Mountain"));
        assert!(basic_text.windows(2).any(|pair| pair == ["Groups", "Core"]));
        assert!(
            basic_text
                .windows(2)
                .any(|pair| pair == ["TX power", "30.0 dBm"])
        );
        assert!(
            basic_text
                .windows(2)
                .any(|pair| pair == ["Antenna gain", "6.0 dBi"])
        );
        for label in [
            "Shortname",
            "Access",
            "RX sensitivity",
            "System loss",
            "Coverage range",
        ] {
            assert!(!basic_text.iter().any(|line| line == label));
        }

        let advanced_text = render_identity(crate::app::InterfaceLevel::Advanced);
        for (label, value) in [
            ("Shortname", "EMtn"),
            ("Access", "Gate 12"),
            ("RX sensitivity", "-110.0 dBm"),
            ("System loss", "1.5 dB"),
        ] {
            assert!(advanced_text.windows(2).any(|pair| pair == [label, value]));
        }
        assert!(advanced_text.iter().any(|line| line == "Coverage range"));
    }
}
