#[cfg(test)]
mod basic_tests {
    use crate::analysis::connectivity::*;
    use crate::analysis::resilience::*;
    use crate::analysis::routing::*;
    use crate::analysis::snapshot::*;
    use std::sync::Arc;

    fn create_test_snapshot() -> NetworkSnapshot {
        // Build a simple chain: 0 -> 1 -> 2
        // with mutual links
        let nodes = vec![
            AnalysisNode {
                node_type: Default::default(),
                radio: Default::default(),
                ix: 0,
                project_id: 1,
                display_name: "Node 0".into(),
                enabled: true,
                is_marker: false,
                is_backbone: true,
                shared_risk_groups: Arc::new([]),
            },
            AnalysisNode {
                node_type: Default::default(),
                radio: Default::default(),
                ix: 1,
                project_id: 2,
                display_name: "Node 1".into(),
                enabled: true,
                is_marker: false,
                is_backbone: false,
                shared_risk_groups: Arc::new([]),
            },
            AnalysisNode {
                node_type: Default::default(),
                radio: Default::default(),
                ix: 2,
                project_id: 3,
                display_name: "Node 2".into(),
                enabled: true,
                is_marker: false,
                is_backbone: false,
                shared_risk_groups: Arc::new([]),
            },
        ];

        let edges = vec![
            AnalysisEdge {
                ix: 0,
                from: 0,
                to: 1,
                rx_power_dbm: -50.0,
                rx_margin_db: 20.0,
                success_probability: 1.0,
                phy_rate_bps: 1e6,
                protocol_efficiency: 0.8,
                latency_ms: 2.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::new([]),
            },
            AnalysisEdge {
                ix: 1,
                from: 1,
                to: 0,
                rx_power_dbm: -50.0,
                rx_margin_db: 20.0,
                success_probability: 1.0,
                phy_rate_bps: 1e6,
                protocol_efficiency: 0.8,
                latency_ms: 2.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::new([]),
            },
            AnalysisEdge {
                ix: 2,
                from: 1,
                to: 2,
                rx_power_dbm: -50.0,
                rx_margin_db: 20.0,
                success_probability: 1.0,
                phy_rate_bps: 1e6,
                protocol_efficiency: 0.8,
                latency_ms: 2.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::new([]),
            },
            AnalysisEdge {
                ix: 3,
                from: 2,
                to: 1,
                rx_power_dbm: -50.0,
                rx_margin_db: 20.0,
                success_probability: 1.0,
                phy_rate_bps: 1e6,
                protocol_efficiency: 0.8,
                latency_ms: 2.0,
                channel_id: None,
                radio_id_from: None,
                radio_id_to: None,
                shared_risk_groups: Arc::new([]),
            },
        ];

        let outgoing = vec![
            Arc::new([0u32]) as Arc<[EdgeIx]>,
            Arc::new([1u32, 2u32]) as Arc<[EdgeIx]>,
            Arc::new([3u32]) as Arc<[EdgeIx]>,
        ];

        let incoming = vec![
            Arc::new([1u32]) as Arc<[EdgeIx]>,
            Arc::new([0u32, 3u32]) as Arc<[EdgeIx]>,
            Arc::new([2u32]) as Arc<[EdgeIx]>,
        ];

        // Indexed `from * V + to`, matching `NetworkSnapshot::pair_offset`.
        let mut edge_by_pair_vec = vec![None; 9];
        edge_by_pair_vec[1] = Some(0); // 0 -> 1
        edge_by_pair_vec[3] = Some(1); // 1 -> 0
        edge_by_pair_vec[5] = Some(2); // 1 -> 2
        edge_by_pair_vec[7] = Some(3); // 2 -> 1

        NetworkSnapshot {
            revision: ScenarioRevision(1),
            nodes: nodes.into(),
            edges: edges.into(),
            outgoing: outgoing.into(),
            incoming: incoming.into(),
            edge_by_pair: edge_by_pair_vec.into(),
            node_project_ids: Arc::new([1, 2, 3]),
            latency_modeled: false,
        }
    }

    fn default_policy() -> LinkPolicy {
        LinkPolicy {
            minimum_margin_db_tenths: 100, // 10.0 dB
            minimum_success_ppm: 900_000,
            minimum_phy_rate_bps: 100_000,
            require_enabled_radios: false,
        }
    }

    #[test]
    fn test_backbone_connectivity() {
        let snapshot = create_test_snapshot();
        let policy = default_policy();

        let result = analyze_backbone_connectivity(&snapshot, &policy, None);
        assert!(result.all_connected);
        assert_eq!(result.backbone_components, 1);
        assert_eq!(result.statuses[0].hop_count_to_backbone, Some(0));
        assert_eq!(result.statuses[1].hop_count_to_backbone, Some(1));
        assert_eq!(result.statuses[2].hop_count_to_backbone, Some(2));
    }

    #[test]
    fn test_best_route() {
        let snapshot = create_test_snapshot();
        let policy = default_policy();

        let req = RouteRequest {
            source: 0,
            destination: 2,
            policy,
            objective: RouteObjective::FewestHops,
            minimum_margin_db_tenths: None,
            avoid_nodes: vec![],
            avoid_risk_groups: vec![],
        };

        let result = find_best_route(&snapshot, &req).unwrap();
        assert_eq!(result.hop_count, 2);
        assert_eq!(result.nodes, vec![0, 1, 2]);
    }

    #[test]
    fn test_articulation_points() {
        let snapshot = create_test_snapshot();
        let policy = default_policy();

        let result = analyze_articulation_points(&snapshot, &policy, false);
        // Node 1 is an articulation point in the chain 0-1-2
        assert_eq!(result.articulation_points.len(), 1);
        assert_eq!(result.articulation_points[0].node, 1);
    }

    #[test]
    fn test_node_failure() {
        let snapshot = create_test_snapshot();
        let policy = default_policy();

        let conn = analyze_backbone_connectivity(&snapshot, &policy, None);
        let baseline: Vec<bool> = conn.statuses.iter().map(|s| s.two_way_reachable).collect();

        // Fail node 1
        let result = simulate_node_failure_topology(&snapshot, &policy, 1, &baseline);
        assert_eq!(result.newly_disconnected_nodes, vec![2]);
    }
}
