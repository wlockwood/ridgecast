//! The legacy site list: one `name,latitude,longitude` row per line.
//!
//! The desktop's File > Import > Legacy Site List and the MCP server share these rules.

use crate::graph::models::{NodeProfile, deterministic_id};
use crate::graph::routing::MeshNetwork;

/// Reads the rows of a site list, skipping any line with fewer than three fields, an
/// unparseable coordinate or a position outside the globe. Each node gets fixed default radio
/// values (20 dBm, -90 dBm sensitivity, 5 dBi, 6 m AGL, 2 dB loss); further fields are ignored.
pub fn parse(contents: &str) -> Vec<NodeProfile> {
    contents
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(',');
            let name = parts.next()?.trim().to_string();
            let lat = parts.next()?.trim().parse::<f64>().ok()?;
            let lon = parts.next()?.trim().parse::<f64>().ok()?;
            ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then(|| {
                NodeProfile {
                    id: deterministic_id(&name),
                    name,
                    lat,
                    lon,
                    tx_power_dbm: Some(20.0),
                    rx_sensitivity_dbm: Some(-90.0),
                    antenna_gain_dbi: Some(5.0),
                    antenna_height_agl: Some(6.0),
                    system_loss_db: Some(2.0),
                    coverage_resolution_m: 10.0,
                    ..NodeProfile::default()
                }
            })
        })
        .collect()
}

/// Assigns IDs for legacy rows whose name hash was zero, before the import edits the mesh.
pub fn resolve_ids(mesh: &mut MeshNetwork, nodes: &mut [NodeProfile]) -> Result<(), String> {
    use std::collections::{HashMap, HashSet};

    let mut assigned: HashMap<_, _> = nodes
        .iter()
        .filter(|node| node.id == 0)
        .map(|node| (node.name.clone(), None))
        .collect();
    if assigned.is_empty() {
        return Ok(());
    }
    let mut missing = assigned.len();
    for node in mesh.nodes() {
        if let Some(id) = assigned.get_mut(&node.name)
            && id.is_none()
        {
            *id = Some(node.id);
            missing -= 1;
            if missing == 0 {
                break;
            }
        }
    }
    let original_next_id = mesh.next_node_id;
    let mut ids = mesh.reserve_node_ids(missing)?;
    if !ids.is_empty() {
        // Non-placeholder rows keep their hashed IDs. Reserve around them even when they
        // do not exist in the live graph yet.
        let fixed_ids: HashSet<_> = nodes
            .iter()
            .filter(|node| node.id != 0)
            .map(|node| node.id)
            .collect();
        for id in &mut ids {
            while fixed_ids.contains(id) {
                match mesh.try_generate_node_id() {
                    Ok(next) => *id = next,
                    Err(error) => {
                        mesh.next_node_id = original_next_id;
                        return Err(error);
                    }
                }
            }
        }
    }
    let mut ids = ids.into_iter();
    for node in nodes.iter_mut().filter(|node| node.id == 0) {
        let assigned = assigned
            .get_mut(&node.name)
            .expect("every placeholder was collected");
        node.id =
            *assigned.get_or_insert_with(|| ids.next().expect("ID reserved for each missing name"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exhausted_legacy_batch_leaves_every_row_and_existing_node_intact() {
        for has_id_zero in [false, true] {
            let mut mesh = MeshNetwork::new();
            if has_id_zero {
                mesh.add_node(NodeProfile {
                    id: 0,
                    name: "Original".into(),
                    ..Default::default()
                });
            }
            mesh.next_node_id = u32::MAX - 1;
            let mut rows = [
                NodeProfile {
                    name: "New site".into(),
                    ..Default::default()
                },
                NodeProfile {
                    name: "Other site".into(),
                    ..Default::default()
                },
            ];
            let initial = rows.clone();
            assert!(resolve_ids(&mut mesh, &mut rows).is_err());
            assert_eq!(rows, initial);
            assert_eq!(mesh.next_node_id, u32::MAX - 1);
            assert_eq!(mesh.get_node(0).is_some(), has_id_zero);

            mesh.compact_node_ids();
            resolve_ids(&mut mesh, &mut rows).unwrap();
            assert_ne!(rows[0].id, rows[1].id);
            assert!(
                rows.iter()
                    .all(|node| node.id != 0 && mesh.get_node(node.id).is_none())
            );
        }
    }

    #[test]
    fn rows_without_a_usable_position_are_skipped() {
        let nodes =
            parse("Alpha, 47.5, -122.25, ignored\nshort,1\nbad,north,0\nfar,91,0\nnan,NaN,0\n");
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            (nodes[0].name.as_str(), nodes[0].lat, nodes[0].lon),
            ("Alpha", 47.5, -122.25)
        );
    }
}
