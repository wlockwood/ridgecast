// Retained original side-panel sort at immutable base 5d190582.
fn original_order(
    mesh: &MeshNetwork,
    mode: NodeSortMode,
    threshold: f64,
    elevation: impl Fn(f64, f64) -> f64,
) -> Vec<NodeId> {
    let mut sorted_nodes: Vec<_> = mesh.nodes().cloned().collect();
    match mode {
        NodeSortMode::HarmonicConnectivity => panic!(
            "new connectivity ordering has its own graph fixtures, outside the legacy oracle"
        ),
        NodeSortMode::Alphabetical => {
            sorted_nodes.sort_by_key(|a| a.active_name().to_lowercase());
        }
        NodeSortMode::GoodLinks => {
            let mut usable_link_counts = HashMap::new();
            for link in mesh.links().filter(|link| link.snr_db >= threshold) {
                *usable_link_counts.entry(link.source_id).or_insert(0usize) += 1;
                *usable_link_counts.entry(link.target_id).or_insert(0usize) += 1;
            }
            sorted_nodes.sort_by(|a, b| {
                usable_link_counts
                    .get(&b.id)
                    .cmp(&usable_link_counts.get(&a.id))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        NodeSortMode::SiteScoreArea | NodeSortMode::SiteScorePopulation => {
            // No scores are supplied here, so every site is unscored: ID order.
            sorted_nodes.sort_by_key(|a| a.id);
        }
        NodeSortMode::Elevation => {
            let elevations: HashMap<_, _> = sorted_nodes
                .iter()
                .map(|node| (node.id, elevation(node.lat, node.lon)))
                .collect();
            sorted_nodes.sort_by(|a, b| {
                elevations[&b.id]
                    .total_cmp(&elevations[&a.id])
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
    }
    sorted_nodes.into_iter().map(|node| node.id).collect()
}

#[derive(Debug)]
struct ExpectedRow {
    peer_name: String,
    is_incoming: bool,
    snr_db: f64,
    distance_m: f64,
}
// Original full-edge scan and sort, unchanged except names/test visit counter.
fn original_rows(
    mesh: &MeshNetwork,
    node: &NodeProfile,
    mode: LinkSortMode,
    threshold: f64,
) -> Vec<ExpectedRow> {
    let mut display_links = Vec::new();
    for link in mesh
        .links()
        .inspect(|_| ORIGINAL_VISITS.set(ORIGINAL_VISITS.get() + 1))
    {
        if link.snr_db >= threshold {
            if link.source_id == node.id {
                if let Some(target) = mesh.get_node(link.target_id) {
                    let distance_m = crate::engine::terrain::haversine_distance_m(
                        node.lat, node.lon, target.lat, target.lon,
                    );
                    display_links.push(ExpectedRow {
                        peer_name: target.name.clone(),
                        is_incoming: false,
                        snr_db: link.snr_db,
                        distance_m,
                    });
                }
            } else if link.target_id == node.id
                && let Some(source) = mesh.get_node(link.source_id)
            {
                let distance_m = crate::engine::terrain::haversine_distance_m(
                    node.lat, node.lon, source.lat, source.lon,
                );
                display_links.push(ExpectedRow {
                    peer_name: source.name.clone(),
                    is_incoming: true,
                    snr_db: link.snr_db,
                    distance_m,
                });
            }
        }
    }

    match mode {
        LinkSortMode::Snr => display_links.sort_by(|a, b| {
            b.snr_db
                .partial_cmp(&a.snr_db)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        LinkSortMode::Distance => display_links.sort_by(|a, b| {
            a.distance_m
                .partial_cmp(&b.distance_m)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        LinkSortMode::Alphabetical => display_links.sort_by_key(|a| a.peer_name.to_lowercase()),
    }

    display_links
}
