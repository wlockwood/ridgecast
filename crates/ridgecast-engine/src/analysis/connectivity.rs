use super::snapshot::{LinkPolicy, NetworkSnapshot, NodeIx};
use std::collections::{HashMap, VecDeque};

/// Per-node reachability relative to the backbone set.
#[derive(Clone, Debug)]
pub struct NodeConnectivityStatus {
    pub node: NodeIx,
    /// A usable path exists from some backbone node to this node.
    pub downlink_reachable: bool,
    /// A usable path exists from this node to some backbone node.
    pub uplink_reachable: bool,
    /// Both of the above; each direction may use a different path.
    pub two_way_reachable: bool,
    /// Fewest hops from this node to any backbone node (uplink direction); `None` if unreachable.
    pub hop_count_to_backbone: Option<u16>,
    /// The backbone node that BFS reached first, i.e. one of the nearest by hops.
    pub preferred_backbone: Option<NodeIx>,
}

#[derive(Clone, Debug)]
pub struct BackboneConnectivityResult {
    /// Every enabled node is two-way reachable from the backbone.
    pub all_connected: bool,
    /// Mutually linked groups among the backbone nodes; see [`count_backbone_components`].
    pub backbone_components: usize,
    /// One entry per snapshot node, in `NodeIx` order.
    pub statuses: Vec<NodeConnectivityStatus>,
}

/// Multi-source BFS over policy-accepted edges; returns a visited flag per node.
///
/// With `use_incoming` the walk follows edges backwards, so the result is the set of nodes that
/// can reach `starts` (uplink); otherwise the set `starts` can reach (downlink). Starts are
/// always marked reachable. Does not consult `enabled`, so callers must mask disabled nodes out
/// of the snapshot or the policy.
pub fn multi_source_reachable(
    snapshot: &NetworkSnapshot,
    starts: &[NodeIx],
    use_incoming: bool,
    policy: &LinkPolicy,
) -> Vec<bool> {
    let mut visited = vec![false; snapshot.nodes.len()];
    let mut queue = VecDeque::new();

    for &start in starts {
        let i = usize::from(start);
        if !visited[i] {
            visited[i] = true;
            queue.push_back(start);
        }
    }

    while let Some(node) = queue.pop_front() {
        let edges = if use_incoming {
            &snapshot.incoming[usize::from(node)]
        } else {
            &snapshot.outgoing[usize::from(node)]
        };

        for &edge_ix in edges.iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !policy.accepts(edge) {
                continue;
            }
            let next = if use_incoming { edge.from } else { edge.to };
            let next_i = usize::from(next);
            if !visited[next_i] {
                visited[next_i] = true;
                queue.push_back(next);
            }
        }
    }

    visited
}

/// Fewest policy-accepted hops from each node to the nearest start, plus which start that is.
///
/// Walks incoming edges, so the count is for the node-to-start (uplink) direction. `None` means
/// no usable path. Starts report 0 hops and themselves; ties go to the start queued first.
pub fn compute_hop_counts(
    snapshot: &NetworkSnapshot,
    starts: &[NodeIx],
    policy: &LinkPolicy,
) -> (Vec<Option<u16>>, Vec<Option<NodeIx>>) {
    let mut hop_counts = vec![None; snapshot.nodes.len()];
    let mut preferred = vec![None; snapshot.nodes.len()];
    let mut queue = VecDeque::new();

    for &start in starts {
        let i = usize::from(start);
        if hop_counts[i].is_none() {
            hop_counts[i] = Some(0);
            preferred[i] = Some(start);
            queue.push_back(start);
        }
    }

    while let Some(node) = queue.pop_front() {
        let current_hops = hop_counts[usize::from(node)].unwrap();
        let current_preferred = preferred[usize::from(node)].unwrap();

        for &edge_ix in snapshot.incoming[usize::from(node)].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            if !policy.accepts(edge) {
                continue;
            }
            let next = edge.from;
            let next_i = usize::from(next);

            if hop_counts[next_i].is_none() {
                hop_counts[next_i] = Some(current_hops + 1);
                preferred[next_i] = Some(current_preferred);
                queue.push_back(next);
            }
        }
    }

    (hop_counts, preferred)
}

/// Number of pieces the backbone itself falls into.
///
/// Walks the mutual graph induced on the backbone set only: two backbone nodes
/// count as joined when a link between them is usable in both directions. More
/// than one component means the network has several independent roots rather
/// than one backbone, which changes what "connected" means for everything
/// downstream.
pub fn count_backbone_components(
    snapshot: &NetworkSnapshot,
    backbone: &[NodeIx],
    policy: &LinkPolicy,
) -> usize {
    let mut members: Vec<NodeIx> = backbone.to_vec();
    members.sort_unstable();
    members.dedup();
    if members.is_empty() {
        return 0;
    }

    let member_index: HashMap<NodeIx, usize> = members
        .iter()
        .copied()
        .enumerate()
        .map(|(index, node)| (node, index))
        .collect();
    let mut adjacency = vec![Vec::new(); members.len()];
    for (from_index, &from) in members.iter().enumerate() {
        for &edge_ix in snapshot.outgoing[usize::from(from)].iter() {
            let edge = &snapshot.edges[edge_ix as usize];
            let Some(&to_index) = member_index.get(&edge.to) else {
                continue;
            };
            if from_index >= to_index || !policy.accepts(edge) {
                continue;
            }
            let Some(reverse_ix) = snapshot.find_edge(edge.to, from) else {
                continue;
            };
            if policy.accepts(&snapshot.edges[reverse_ix as usize]) {
                adjacency[from_index].push(to_index);
                adjacency[to_index].push(from_index);
            }
        }
    }

    let mut seen = vec![false; members.len()];
    let mut components = 0usize;
    for start in 0..members.len() {
        if seen[start] {
            continue;
        }
        components += 1;
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(current) = stack.pop() {
            for &neighbor in &adjacency[current] {
                if !seen[neighbor] {
                    seen[neighbor] = true;
                    stack.push(neighbor);
                }
            }
        }
    }
    components
}

/// Classifies every node by uplink/downlink reachability to the backbone.
///
/// `backbone_nodes` of `None` uses the snapshot's enabled backbone nodes. Reachability follows
/// directed edges accepted by `policy`; it is not required to use the same path both ways.
pub fn analyze_backbone_connectivity(
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    backbone_nodes: Option<&[NodeIx]>,
) -> BackboneConnectivityResult {
    let default_backbones: Vec<NodeIx>;
    let starts = if let Some(b) = backbone_nodes {
        b
    } else {
        default_backbones = snapshot
            .nodes
            .iter()
            .filter(|n| n.is_backbone && n.enabled)
            .map(|n| n.ix)
            .collect();
        &default_backbones
    };

    // Downlink reachability (from backbone to nodes)
    let downlink = multi_source_reachable(snapshot, starts, false, policy);

    // Uplink reachability (from nodes to backbone)
    let uplink = multi_source_reachable(snapshot, starts, true, policy);

    // Two-way reachability
    let mut all_connected = true;
    let mut statuses = Vec::with_capacity(snapshot.nodes.len());

    let (hop_counts, preferred) = compute_hop_counts(snapshot, starts, policy);

    for (i, node) in snapshot.nodes.iter().enumerate() {
        let is_dl = downlink[i];
        let is_ul = uplink[i];
        let is_two_way = is_dl && is_ul;

        if node.enabled && !is_two_way {
            all_connected = false;
        }

        statuses.push(NodeConnectivityStatus {
            node: node.ix,
            downlink_reachable: is_dl,
            uplink_reachable: is_ul,
            two_way_reachable: is_two_way,
            hop_count_to_backbone: hop_counts[i],
            preferred_backbone: preferred[i],
        });
    }

    let backbone_components = count_backbone_components(snapshot, starts, policy);

    BackboneConnectivityResult {
        all_connected,
        backbone_components,
        statuses,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, any_link};

    #[test]
    fn a_single_joined_backbone_is_one_component() {
        // Two backbone hubs linked to each other, plus a leaf.
        let snapshot = SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .backbone(1)
            .mutual(0, 1)
            .mutual(1, 2)
            .build();
        assert_eq!(
            count_backbone_components(&snapshot, &[0, 1], &any_link()),
            1
        );
    }

    #[test]
    fn a_fragmented_backbone_is_reported_as_several_components() {
        // Two hubs that only meet through a non-backbone relay are still two
        // separate roots as far as the backbone itself is concerned.
        let snapshot = SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .backbone(2)
            .mutual(0, 1)
            .mutual(1, 2)
            .build();
        assert_eq!(
            count_backbone_components(&snapshot, &[0, 2], &any_link()),
            2
        );
    }

    #[test]
    fn a_one_way_link_does_not_join_two_hubs() {
        let snapshot = SnapshotBuilder::with_nodes(2)
            .backbone(0)
            .backbone(1)
            .directed(0, 1, 20.0)
            .build();
        assert_eq!(
            count_backbone_components(&snapshot, &[0, 1], &any_link()),
            2
        );
    }

    #[test]
    fn no_backbone_is_zero_components() {
        let snapshot = SnapshotBuilder::with_nodes(2).mutual(0, 1).build();
        assert_eq!(count_backbone_components(&snapshot, &[], &any_link()), 0);
    }

    #[test]
    fn a_policy_floor_can_fragment_the_backbone() {
        let snapshot = SnapshotBuilder::with_nodes(2)
            .backbone(0)
            .backbone(1)
            .mutual_at(0, 1, 4.0)
            .build();
        assert_eq!(
            count_backbone_components(&snapshot, &[0, 1], &any_link()),
            1
        );
        assert_eq!(
            count_backbone_components(
                &snapshot,
                &[0, 1],
                &crate::analysis::fixtures::at_least(10.0)
            ),
            2
        );
    }
}
