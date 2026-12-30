use super::*;
use crate::app::ui::windows::BulkNodeEdit;

fn node(id: u32) -> NodeProfile {
    NodeProfile {
        id,
        name: id.to_string(),
        lat: 47.6,
        lon: -122.3,
        ..NodeProfile::default()
    }
}

#[test]
fn network_history_distinguishes_workspace_from_shared_edits() {
    let settings = super::super::NetworkSettings::capture(&MeshNetwork::new());
    let mut colors_changed = settings.clone();
    colors_changed.config.smooth_coverage_colors = !settings.config.smooth_coverage_colors;
    let colors = NetworkCommand::SettingsChanged {
        before: settings.clone(),
        after: colors_changed,
    };
    let mut frequency_changed = settings.clone();
    frequency_changed.frequency_mhz += 1.0;
    let frequency = NetworkCommand::SettingsChanged {
        before: settings,
        after: frequency_changed,
    };
    let ranges = NetworkCommand::NodeCoverageRangesReset(vec![(1, 500.0)]);

    assert_eq!(history_permission(&colors), HistoryPermission::Workspace);
    assert_eq!(history_permission(&ranges), HistoryPermission::Workspace);
    assert_eq!(history_permission(&frequency), HistoryPermission::Catalog);
    assert_eq!(
        history_permission(&NetworkCommand::Compound(vec![
            ranges,
            NetworkCommand::NodeAdded(node(1))
        ])),
        HistoryPermission::Nodes,
    );
    assert_eq!(
        history_permission(&NetworkCommand::Compound(vec![colors, frequency])),
        HistoryPermission::Catalog,
    );
}

fn link(source: u32, target: u32) -> DirectedLink {
    DirectedLink {
        source_id: source,
        target_id: target,
        path_loss_db: 100.0,
        snr_db: 12.0,
        rsl_dbm: -80.0,
        receiver_noise: None,
        provenance: Default::default(),
    }
}

fn populated_mesh() -> MeshNetwork {
    let mut mesh = MeshNetwork::new();
    for id in [1, 2, 3] {
        mesh.add_node(node(id));
    }
    mesh.add_link(link(1, 2));
    mesh.add_link(link(2, 1));
    mesh.add_link(link(2, 3));
    mesh
}

fn link_pairs(mesh: &MeshNetwork) -> Vec<(u32, u32)> {
    let mut pairs: Vec<_> = mesh.links().map(|l| (l.source_id, l.target_id)).collect();
    pairs.sort();
    pairs
}

#[test]
fn a_bulk_removal_round_trips_nodes_and_their_links() {
    let mut mesh = populated_mesh();
    let parallel_link = mesh.links().next().unwrap().clone();
    mesh.add_link(parallel_link);
    let before_links = link_pairs(&mesh);
    let removed = capture_removed_nodes(&mesh, &[1, 2]);
    remove_nodes_again(&mut mesh, &removed);
    assert!(mesh.get_node(1).is_none() && mesh.get_node(2).is_none());
    assert!(link_pairs(&mesh).is_empty());

    // Undo restores every node and every link, including the a<->b pair
    // that lives entirely inside the batch.
    restore_removed_nodes(&mut mesh, &removed);
    assert_eq!(mesh.nodes().count(), 3);
    assert_eq!(link_pairs(&mesh), before_links);

    // Redo takes it back out again.
    remove_nodes_again(&mut mesh, &removed);
    assert_eq!(mesh.nodes().count(), 1);
    assert!(link_pairs(&mesh).is_empty());
}

/// An import both creates nodes and writes over ones already present. Undo
/// has to tell those apart: the created ones go away, the overwritten ones
/// go back to the profile the import displaced.
#[test]
fn an_import_round_trips_created_and_overwritten_nodes() {
    let mut mesh = MeshNetwork::new();
    let mut original = node(1);
    original.name = "kept".to_string();
    original.tx_power_dbm = Some(27.0);
    mesh.add_node(original.clone());

    let mut overwrite = node(1);
    overwrite.name = "imported".to_string();
    overwrite.tx_power_dbm = Some(33.0);
    let created = node(2);
    let entries = vec![
        (Some(original.clone()), overwrite.clone()),
        (None, created.clone()),
    ];

    apply_imported_nodes(&mut mesh, &entries, true);
    assert_eq!(mesh.get_node(1).unwrap(), &overwrite);
    assert_eq!(mesh.get_node(2).unwrap(), &created);

    apply_imported_nodes(&mut mesh, &entries, false);
    assert_eq!(
        mesh.get_node(1).unwrap(),
        &original,
        "the overwritten node kept the imported profile",
    );
    assert!(
        mesh.get_node(2).is_none(),
        "the node the import created outlived the undo",
    );

    apply_imported_nodes(&mut mesh, &entries, true);
    assert_eq!(mesh.get_node(1).unwrap(), &overwrite);
    assert_eq!(mesh.get_node(2).unwrap(), &created);
}

/// A node an import creates *and* then overwrites in the same batch must
/// not survive the undo just because the later entry restored it.
#[test]
fn an_import_that_touches_one_node_twice_still_undoes_cleanly() {
    let mut mesh = MeshNetwork::new();
    let first = node(1);
    let mut second = node(1);
    second.name = "second pass".to_string();
    let entries = vec![(None, first), (Some(node(1)), second)];

    apply_imported_nodes(&mut mesh, &entries, true);
    assert_eq!(mesh.nodes().count(), 1);

    apply_imported_nodes(&mut mesh, &entries, false);
    assert!(
        mesh.get_node(1).is_none(),
        "a node the batch created was left behind by the undo",
    );
}

/// Frequency, colouring thresholds, and ambient noise are edited as one set of network
/// properties, so one entry has to put every one of them back.
#[test]
fn network_settings_round_trip_together() {
    let mut mesh = MeshNetwork::new();
    let before = crate::app::NetworkSettings::capture(&mesh);

    mesh.frequency_mhz = 2_400.0;
    mesh.config.snr_color_good = 31.0;
    mesh.config.best_unit_threshold = -4.0;
    mesh.config.ambient_noise.adjacent_band_desense_db = 0.0;
    mesh.config
        .ambient_noise
        .shared_band_occupancy_db
        .insert("902-928 MHz ISM".to_string(), 6.0);
    let after = crate::app::NetworkSettings::capture(&mesh);
    assert_ne!(before, after);

    before.restore(&mut mesh);
    assert_eq!(crate::app::NetworkSettings::capture(&mesh), before);

    after.restore(&mut mesh);
    assert_eq!(mesh.frequency_mhz, 2_400.0);
    assert_eq!(mesh.config.snr_color_good, 31.0);
    assert_eq!(mesh.config.best_unit_threshold, -4.0);
    assert_eq!(mesh.config.ambient_noise.adjacent_band_desense_db, 0.0);
    assert_eq!(
        mesh.config.ambient_noise.shared_band_occupancy_db["902-928 MHz ISM"],
        6.0
    );
}

#[test]
fn a_bulk_edit_round_trips_only_the_fields_it_touched() {
    let mut mesh = MeshNetwork::new();
    let mut first = node(1);
    first.tx_power_dbm = Some(30.0);
    first.enabled = true;
    let mut second = node(2);
    second.tx_power_dbm = None;
    second.enabled = false;
    mesh.add_node(first.clone());
    mesh.add_node(second.clone());

    let profiles: Vec<NodeProfile> = mesh.nodes().cloned().collect();
    let mut edit = BulkNodeEdit::new(&profiles, 30.0);
    // The nodes disagree on both of these, and only "enabled" is armed.
    assert!(edit.tx_power_dbm.mixed);
    assert!(edit.enabled.mixed);
    edit.enabled.apply = true;
    edit.enabled.value = false;

    let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
        .iter()
        .filter_map(|before| {
            let mut after = before.clone();
            edit.apply_to(&mut after);
            (after != *before).then(|| (before.clone(), after))
        })
        .collect();
    // Only "a" actually changes; "b" was already disabled.
    assert_eq!(pairs.len(), 1);

    apply_edited_nodes(&mut mesh, &pairs, true);
    assert!(!mesh.get_node(1).unwrap().enabled);
    // The untouched override survives the edit in both directions.
    assert_eq!(mesh.get_node(1).unwrap().tx_power_dbm, Some(30.0));
    assert_eq!(mesh.get_node(2).unwrap().tx_power_dbm, None);

    apply_edited_nodes(&mut mesh, &pairs, false);
    assert_eq!(mesh.get_node(1).unwrap(), &first);
    assert_eq!(mesh.get_node(2).unwrap(), &second);

    apply_edited_nodes(&mut mesh, &pairs, true);
    assert!(!mesh.get_node(1).unwrap().enabled);
    assert_eq!(mesh.get_node(1).unwrap().tx_power_dbm, Some(30.0));
}

#[test]
fn a_bulk_edit_can_clear_and_set_optional_overrides() {
    let mut mesh = MeshNetwork::new();
    let mut first = node(1);
    first.coverage_range_m = Some(12_000.0);
    first.antenna_gain_dbi = Some(9.0);
    let mut second = node(2);
    second.coverage_range_m = None;
    second.antenna_gain_dbi = Some(3.0);
    mesh.add_node(first.clone());
    mesh.add_node(second.clone());

    let profiles: Vec<NodeProfile> = {
        let mut v: Vec<NodeProfile> = mesh.nodes().cloned().collect();
        v.sort_by_key(|a| a.id);
        v
    };
    let mut edit = BulkNodeEdit::new(&profiles, 30.0);
    // Set every node's range to 5 km and drop the gain override entirely.
    edit.coverage_range_km.apply = true;
    edit.coverage_range_km.override_on = true;
    edit.coverage_range_km.value = 5.0;
    edit.antenna_gain_dbi.apply = true;
    edit.antenna_gain_dbi.override_on = false;

    let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
        .iter()
        .map(|before| {
            let mut after = before.clone();
            edit.apply_to(&mut after);
            (before.clone(), after)
        })
        .collect();
    apply_edited_nodes(&mut mesh, &pairs, true);
    for id in [1, 2] {
        let node = mesh.get_node(id).unwrap();
        assert_eq!(node.coverage_range_m, Some(5_000.0));
        assert_eq!(node.antenna_gain_dbi, None);
    }

    apply_edited_nodes(&mut mesh, &pairs, false);
    assert_eq!(mesh.get_node(1).unwrap(), &first);
    assert_eq!(mesh.get_node(2).unwrap(), &second);
}

#[test]
fn an_untouched_bulk_edit_writes_nothing() {
    let profiles = vec![node(1), node(2)];
    let edit = BulkNodeEdit::new(&profiles, 30.0);
    assert!(!edit.has_changes());

    let mut after = profiles[0].clone();
    edit.apply_to(&mut after);
    assert_eq!(after, profiles[0]);
}

#[test]
fn a_uniform_selection_is_not_reported_as_mixed() {
    let mut first = node(1);
    let mut second = node(2);
    for node in [&mut first, &mut second] {
        node.tx_power_dbm = Some(27.0);
        node.enabled = false;
    }
    let edit = BulkNodeEdit::new(&[first, second], 30.0);
    assert!(!edit.tx_power_dbm.mixed);
    assert!(edit.tx_power_dbm.override_on);
    assert_eq!(edit.tx_power_dbm.value, 27.0);
    assert!(!edit.enabled.mixed);
    assert!(!edit.enabled.value);
}

#[test]
fn a_bulk_edit_can_set_and_clear_range_circles() {
    let mut mesh = MeshNetwork::new();
    let first = node(1);
    let second = node(2);
    mesh.add_node(first.clone());
    mesh.add_node(second.clone());

    let profiles: Vec<NodeProfile> = vec![first.clone(), second.clone()];
    let mut edit = BulkNodeEdit::new(&profiles, 30.0);
    edit.range_circles.apply = true;
    edit.range_circles.value = Some(crate::graph::models::RangeCirclesConfig {
        spacing_m: 1000.0,
        max_distance_m: 5000.0,
        color: [255, 255, 255, 255],
        outline_color: [0, 0, 0, 200],
        distance_labels: crate::graph::models::RangeCircleDistanceLabels::Metric,
        line_width: 1.5,
        outline_width: 3.0,
        text_size: 11.0,
    });

    let pairs: Vec<(NodeProfile, NodeProfile)> = profiles
        .iter()
        .map(|before| {
            let mut after = before.clone();
            edit.apply_to(&mut after);
            (before.clone(), after)
        })
        .collect();
    apply_edited_nodes(&mut mesh, &pairs, true);

    for id in [1, 2] {
        let n = mesh.get_node(id).unwrap();
        assert!(n.range_circles.is_some());
        let cfg = n.range_circles.as_ref().unwrap();
        assert_eq!(cfg.spacing_m, 1000.0);
        assert_eq!(cfg.max_distance_m, 5000.0);
        assert_eq!(cfg.color, [255, 255, 255, 255]);
    }

    // Clear range circles via bulk edit
    let mut edit_clear = BulkNodeEdit::new(&[mesh.get_node(1).unwrap().clone()], 30.0);
    edit_clear.range_circles.apply = true;
    edit_clear.range_circles.value = None;
    let mut after_clear = mesh.get_node(1).unwrap().clone();
    edit_clear.apply_to(&mut after_clear);
    assert!(after_clear.range_circles.is_none());
}

#[test]
fn bulk_edit_group_modes_add_remove_and_replace_cleanly() {
    use crate::app::ui::windows::BulkGroupMode;

    let mut first = node(1);
    first.groups = vec!["alpha".into(), "shared".into()];
    let mut second = node(2);
    second.groups = vec!["shared".into()];
    let profiles = vec![first.clone(), second.clone()];

    // Mixed group selection starts unarmed with empty selected list.
    let mut add_edit = BulkNodeEdit::new(&profiles, 30.0);
    assert!(add_edit.groups_mixed);
    assert!(!add_edit.has_changes());
    add_edit.groups_apply = true;
    add_edit.groups_mode = BulkGroupMode::AddToGroups;
    add_edit.groups_selected = vec!["beta".into()];

    let mut a1 = first.clone();
    let mut a2 = second.clone();
    add_edit.apply_to(&mut a1);
    add_edit.apply_to(&mut a2);
    assert_eq!(a1.groups, vec!["alpha", "beta", "shared"]);
    assert_eq!(a2.groups, vec!["beta", "shared"]);

    // Remove mode strips only specified groups.
    let mut remove_edit = BulkNodeEdit::new(&[a1.clone(), a2.clone()], 30.0);
    remove_edit.groups_apply = true;
    remove_edit.groups_mode = BulkGroupMode::RemoveFromGroups;
    remove_edit.groups_selected = vec!["shared".into()];
    remove_edit.apply_to(&mut a1);
    remove_edit.apply_to(&mut a2);
    assert_eq!(a1.groups, vec!["alpha", "beta"]);
    assert_eq!(a2.groups, vec!["beta"]);

    // Replace mode sets every node's groups to the exact target set.
    let mut replace_edit = BulkNodeEdit::new(&[a1.clone(), a2.clone()], 30.0);
    replace_edit.groups_apply = true;
    replace_edit.groups_mode = BulkGroupMode::ReplaceGroups;
    replace_edit.groups_selected = vec!["backbone".into()];
    replace_edit.apply_to(&mut a1);
    replace_edit.apply_to(&mut a2);
    assert_eq!(a1.groups, vec!["backbone"]);
    assert_eq!(a2.groups, vec!["backbone"]);
}
