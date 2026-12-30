//! Resolve durable identities before considering location. Geographic pairs
//! are suggestions until the operator accepts them for this dataset.
use super::*;

pub const MAX_MATCH_METRES: f64 = 100.0;
const REVIEW_METRES: f64 = 500.0;
const MAX_SUGGESTIONS: usize = 8;

/// Waev identifies a station by the first eight bytes of its public key.
pub fn waev_id_from_public_key(key: &str) -> Option<String> {
    let key = key.trim();
    (key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| key[..16].to_ascii_uppercase())
}

fn identity(node: &NodeProfile) -> Option<String> {
    node.attributes
        .get(WAEV_ID_ATTRIBUTE)
        .and_then(|id| normalized_id(id))
        .or_else(|| {
            node.attributes
                .get("public_key")
                .and_then(|k| waev_id_from_public_key(k))
        })
}

// Keep the candidate list bounded even for dense imports with many
// identical coordinates. Do not allocate names for distant alternatives.
fn suggest(row: &mut NodeMatch, node: &NodeProfile, distance_m: f64) {
    let position = row.candidates.partition_point(|other| {
        other
            .distance_m
            .total_cmp(&distance_m)
            .then(other.node_id.cmp(&node.id))
            .is_lt()
    });
    if position < MAX_SUGGESTIONS {
        if row.candidates.len() == MAX_SUGGESTIONS {
            row.candidates.pop();
        }
        row.candidates.insert(
            position,
            MatchCandidate {
                node_id: node.id,
                node_name: node.active_name(),
                distance_m,
            },
        );
    }
}

fn separated(first: f64, second: f64) -> bool {
    second >= (first + 25.0).max(first * 2.0)
}

// Retain only the two shortest distances per radio. Equal distances occupy
// both slots so co-located stations cannot win a tie by iteration order.
struct Nearest {
    first: f64,
    second: f64,
}

impl Default for Nearest {
    fn default() -> Self {
        Self {
            first: f64::INFINITY,
            second: f64::INFINITY,
        }
    }
}

impl Nearest {
    fn record(&mut self, distance: f64) {
        if distance < self.first {
            self.second = self.first;
            self.first = distance;
        } else if distance < self.second {
            self.second = distance;
        }
    }
}

/// Shared by Compare, the solver and node conversion, including before the
/// first comparison. Only explicit and manual matches populate node_id.
pub fn station_matches(
    stations: &[MapStation],
    mesh: &MeshNetwork,
    session_mappings: &HashMap<String, NodeId>,
    cancel: &AtomicBool,
) -> Result<Vec<NodeMatch>, String> {
    check_canceled(cancel)?;
    let mut explicit = HashMap::<String, Vec<&NodeProfile>>::new();
    let mut nearby = Vec::new();
    for node in mesh.nodes() {
        check_canceled(cancel)?;
        if let Some(id) = identity(node) {
            let group = explicit.entry(id).or_default();
            if node.enabled {
                group.push(node);
            }
        } else if node.enabled && valid_position(node.lat, node.lon) {
            nearby.push(node);
        }
    }
    nearby.sort_unstable_by(|a, b| a.lat.total_cmp(&b.lat));
    let mut claims = HashMap::<NodeId, usize>::new();
    for station in stations {
        check_canceled(cancel)?;
        if let Some(&node) = session_mappings.get(&station.id) {
            *claims.entry(node).or_default() += 1;
        }
    }

    let mut reverse = HashMap::<NodeId, Nearest>::new();
    let mut matches = Vec::with_capacity(stations.len());
    for station in stations {
        check_canceled(cancel)?;
        let id = &station.id;
        let mut row = NodeMatch {
            waev_id: id.clone(),
            lat: station.lat,
            lon: station.lon,
            status: MatchStatus::Unmatched,
            node_id: None,
            node_name: None,
            distance_m: None,
            candidates: Vec::new(),
        };
        let distance =
            |node: &NodeProfile| haversine_distance_m(station.lat, station.lon, node.lat, node.lon);
        let mut assign = |status, node: &NodeProfile| {
            let metres = distance(node);
            row.status = status;
            row.node_id = Some(node.id);
            row.node_name = Some(node.active_name());
            row.distance_m = metres.is_finite().then_some(metres);
        };
        if let Some(&node_id) = session_mappings.get(id) {
            if let Some(node) = mesh.get_node(node_id).filter(|n| n.enabled)
                && claims.get(&node_id) == Some(&1)
            {
                assign(MatchStatus::Manual, node);
            } else {
                row.status = MatchStatus::Ambiguous;
            }
        } else if let Some(nodes) = explicit.get(id) {
            if let [node] = nodes.as_slice()
                && !claims.contains_key(&node.id)
            {
                assign(MatchStatus::Explicit, node);
            } else if nodes.is_empty() {
                row.status = MatchStatus::Disabled;
            } else {
                row.status = MatchStatus::Ambiguous;
                for node in nodes {
                    check_canceled(cancel)?;
                    suggest(&mut row, node, distance(node));
                }
            }
        } else {
            // Conservative latitude prefilter. Great-circle distance handles
            // high latitudes and the date line without a longitude cutoff.
            let band = REVIEW_METRES / 110_000.0;
            let lower = nearby.partition_point(|node| node.lat < station.lat - band);
            let upper = nearby.partition_point(|node| node.lat <= station.lat + band);
            for node in &nearby[lower..upper] {
                check_canceled(cancel)?;
                if claims.contains_key(&node.id) {
                    continue;
                }
                let distance = distance(node);
                if distance <= REVIEW_METRES {
                    reverse.entry(node.id).or_default().record(distance);
                    suggest(&mut row, node, distance);
                    row.status = MatchStatus::Review;
                }
            }
        }
        matches.push(row);
    }

    for row in &mut matches {
        check_canceled(cancel)?;
        if row.status == MatchStatus::Review
            && let Some(first) = row.candidates.first()
            && first.distance_m <= MAX_MATCH_METRES
            && row
                .candidates
                .get(1)
                .is_none_or(|second| separated(first.distance_m, second.distance_m))
            && let Some(back) = reverse.get(&first.node_id)
            && first.distance_m == back.first
            && separated(back.first, back.second)
        {
            row.status = MatchStatus::Nearby;
        }
    }
    matches.sort_unstable_by(|a, b| a.waev_id.cmp(&b.waev_id));
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "AAAAAAAAAAAAAAAA";
    const B: &str = "BBBBBBBBBBBBBBBB";

    fn station(id: &str, metres: f64) -> MapStation {
        MapStation {
            id: id.into(),
            role: "repeater".into(),
            lat: 47.0 + metres / 111_200.0,
            lon: -122.0,
        }
    }

    fn node(id: NodeId, metres: f64) -> NodeProfile {
        let site = station(A, metres);
        NodeProfile {
            id,
            lat: site.lat,
            lon: site.lon,
            ..Default::default()
        }
    }

    fn classify(stations: &[MapStation], nodes: Vec<NodeProfile>) -> Vec<NodeMatch> {
        let mut mesh = MeshNetwork::new();
        for n in nodes {
            mesh.add_node(n);
        }
        station_matches(stations, &mesh, &HashMap::new(), &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn mutual_nearest_requires_separation_on_both_sides() {
        let a = station(A, 0.);
        let rows = classify(
            &[station(B, 30.), a.clone()],
            vec![node(9, 90.), node(1, 2.)],
        );
        assert_eq!(rows[0].status, MatchStatus::Nearby);
        assert_eq!(rows[0].candidates[0].node_id, 1);
        assert!(rows[0].node_id.is_none());
        assert_eq!(rows[1].status, MatchStatus::Review);
        for gap in [0., 3., 22.] {
            let rows = classify(&[a.clone(), station(B, gap)], vec![node(1, 0.)]);
            assert!(rows.iter().all(|r| r.status == MatchStatus::Review));
            let rows = classify(std::slice::from_ref(&a), vec![node(2, gap), node(1, 0.)]);
            assert_eq!(rows[0].status, MatchStatus::Review);
            assert_eq!(rows[0].candidates[0].node_id, 1);
        }
        let rows = classify(&[a], vec![node(1, 80.), node(2, 120.)]);
        assert_eq!(rows[0].status, MatchStatus::Review);
    }

    #[test]
    fn a_crowded_site_keeps_only_the_nearest_eight_and_stays_unassigned() {
        let nodes = (1..=40).rev().map(|id| node(id, id as f64)).collect();
        let rows = classify(&[station(A, 0.)], nodes);
        assert_eq!(rows[0].status, MatchStatus::Review);
        assert_eq!(
            rows[0]
                .candidates
                .iter()
                .map(|c| c.node_id)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn distant_suggestions_are_review_only_and_search_is_bounded() {
        let rows = classify(&[station(A, 0.), station(B, 1500.)], vec![node(9, 300.)]);
        assert_eq!(rows[0].status, MatchStatus::Review);
        assert_eq!(rows[1].status, MatchStatus::Unmatched);
        assert!(rows[1].candidates.is_empty());
        assert!(
            station_matches(
                &[],
                &MeshNetwork::new(),
                &HashMap::new(),
                &AtomicBool::new(true)
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_keys_and_disabled_or_duplicate_ids_do_not_fall_back_to_location() {
        let mut a = node(1, 1000.);
        a.attributes.insert("public_key".into(), "a".repeat(64));
        let mut b = node(2, 0.);
        b.attributes.insert("waev_id".into(), B.into());
        b.enabled = false;
        let rows = classify(
            &[station(A, 0.), station(B, 0.)],
            vec![a.clone(), b, node(3, 0.)],
        );
        assert_eq!(rows[0].node_id, Some(1));
        assert_eq!(rows[1].status, MatchStatus::Disabled);
        let mut duplicate = node(4, 5.);
        duplicate.attributes.insert("waev_id".into(), A.into());
        let rows = classify(&[station(A, 0.)], vec![a, duplicate, node(3, 0.)]);
        assert_eq!(rows[0].status, MatchStatus::Ambiguous);
        assert_eq!(rows[0].candidates.len(), 2);
        assert!(rows[0].node_id.is_none());
    }
}
