//! Directed minimum hop counts and per-carrier offered load. One reverse
//! breadth-first traversal serves all transmitters, even on a large network.
use super::{
    jobs::{AnalysisError, CancellationToken},
    snapshot::{LinkPolicy, NetworkSnapshot, NodeIx},
};
use crate::graph::{
    models::NodeId,
    regulatory::{Advisory, Screen},
    routing::MeshNetwork,
};

pub struct RadioCheck {
    pub screen: Screen,
    pub target: Option<NodeIx>,
    pub frequency_mhz: f64,
    pub rows: Vec<RadioRow>,
    pub utilization_percent: f64,
    pub missing_traffic: usize,
}

pub struct RadioRow {
    pub id: NodeId,
    pub frequency_mhz: f64,
    pub hops: Option<u16>,
    pub limit: Option<u8>,
    pub airtime_ms: Option<f64>,
    pub transmissions_per_hour: Option<u32>,
    pub duty_percent: Option<f64>,
    pub channel_percent: f64,
    pub eirp_dbm: f64,
    pub erp_dbm: f64,
    pub advisory: Advisory,
}

impl RadioRow {
    pub fn over_limit(&self) -> bool {
        self.hops
            .zip(self.limit)
            .is_some_and(|(h, l)| h > u16::from(l))
    }
}

fn hops_to(
    graph: &NetworkSnapshot,
    policy: &LinkPolicy,
    target: Option<NodeIx>,
    cancel: &CancellationToken,
) -> Result<Vec<Option<u16>>, AnalysisError> {
    let mut hops = vec![None; graph.nodes.len()];
    let Some(target) = target else {
        return Ok(hops);
    };
    *hops
        .get_mut(usize::from(target))
        .ok_or_else(|| AnalysisError::InvalidInput("Invalid radio check target".into()))? =
        Some(0u16);
    let mut queue = std::collections::VecDeque::from([(target, 0u16)]);
    while let Some((node, depth)) = queue.pop_front() {
        cancel.check()?;
        for &ix in graph.incoming[usize::from(node)].iter() {
            cancel.check()?;
            let edge = &graph.edges[ix as usize];
            let seen = &mut hops[usize::from(edge.from)];
            // The snapshot contains at most u16::MAX nodes. A shortest
            // simple path crosses at most that many minus one edges.
            if seen.is_none() && policy.accepts(edge) {
                *seen = Some(depth + 1);
                queue.push_back((edge.from, depth + 1));
            }
        }
    }
    Ok(hops)
}

pub fn analyze(
    mesh: &MeshNetwork,
    graph: &NetworkSnapshot,
    policy: &LinkPolicy,
    target: Option<NodeIx>,
    screen: Screen,
    cancel: &CancellationToken,
) -> Result<RadioCheck, AnalysisError> {
    cancel.check()?;
    let hops = hops_to(graph, policy, target, cancel)?;
    let mut rows = Vec::with_capacity(graph.nodes.len());
    let mut loads = std::collections::HashMap::<u64, f64>::new();
    let mut missing_traffic = 0;
    for (node, hops) in graph.nodes.iter().zip(hops) {
        cancel.check()?;
        let profile = mesh
            .get_node(node.project_id)
            .ok_or_else(|| AnalysisError::InvalidInput("Missing radio profile".into()))?;
        let system = profile
            .system_id
            .as_deref()
            .and_then(|id| mesh.get_system(id));
        let phy = system.and_then(|s| s.lora);
        let radio = profile.resolve(system);
        let duty_percent = phy.and_then(|p| p.duty_percent());
        let frequency_mhz = radio.radio.mhz(mesh.frequency_mhz);
        if let Some(load) = duty_percent {
            *loads.entry(frequency_mhz.to_bits()).or_default() += load;
        } else {
            missing_traffic += 1;
        }
        rows.push(RadioRow {
            channel_percent: 0.,
            frequency_mhz,
            id: node.project_id,
            hops,
            limit: phy.map(|p| p.hop_limit),
            airtime_ms: phy.and_then(|p| p.airtime_ms()),
            transmissions_per_hour: phy.map(|p| p.transmissions_per_hour),
            duty_percent,
            eirp_dbm: radio.eirp(),
            erp_dbm: radio.erp_dbm(),
            advisory: screen.evaluate(&radio, frequency_mhz, phy),
        });
    }
    if rows.is_empty() {
        return Err(AnalysisError::InvalidInput(
            "No active radios to check.".into(),
        ));
    }
    for row in &mut rows {
        row.channel_percent = loads
            .get(&row.frequency_mhz.to_bits())
            .copied()
            .unwrap_or_default();
    }
    let utilization_percent = loads.values().copied().fold(0., f64::max);
    Ok(RadioCheck {
        screen,
        target,
        rows,
        utilization_percent,
        missing_traffic,
        frequency_mhz: mesh.frequency_mhz,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{SnapshotBuilder, at_least};
    use crate::graph::{
        lora::LoRaPhy,
        models::{NodeProfile, SystemProfile},
    };

    #[test]
    fn directed_routes_toward_one_target_honor_margin_and_hop_limit() {
        let graph = SnapshotBuilder::with_nodes(4)
            .directed(0, 1, 10.)
            .directed(1, 2, 10.)
            .directed(2, 3, 10.)
            .directed(0, 2, -1.)
            .build();
        let mut mesh = MeshNetwork::new();
        let packet = LoRaPhy {
            hop_limit: 1,
            ..LoRaPhy::MESHTASTIC
        };
        mesh.add_system(SystemProfile {
            id: "a".into(),
            lora: Some(packet),
            ..Default::default()
        });
        for id in 0..4 {
            mesh.add_node(NodeProfile {
                id,
                system_id: (id != 3).then(|| "a".into()),
                ..Default::default()
            });
        }
        let cancel = CancellationToken::default();
        let run = |target| {
            analyze(
                &mesh,
                &graph,
                &at_least(0.),
                target,
                Screen::default(),
                &cancel,
            )
        };
        let report = run(Some(2)).unwrap();
        assert_eq!(
            report.rows.iter().map(|r| r.hops).collect::<Vec<_>>(),
            [Some(2), Some(1), Some(0), None]
        );
        assert!(report.rows[0].over_limit());
        assert!(!report.rows[1].over_limit());
        assert_eq!(report.missing_traffic, 1);
        assert!((report.utilization_percent - packet.duty_percent().unwrap() * 3.).abs() < 1e-8);
        assert!(run(None).unwrap().rows.iter().all(|r| r.hops.is_none()));
        assert!(run(Some(9)).is_err());
        cancel.cancel();
        assert!(matches!(run(None), Err(AnalysisError::Canceled)));
        let mut other = mesh.get_node(1).unwrap().clone();
        other.radio.frequency_hz = Some(433_075_000);
        mesh.update_node(1, other);
        let split = analyze(
            &mesh,
            &graph,
            &at_least(0.),
            None,
            Screen::default(),
            &CancellationToken::default(),
        )
        .unwrap();
        let load = packet.duty_percent().unwrap();
        assert_eq!(split.rows[1].channel_percent, load);
        assert_eq!(split.rows[0].channel_percent, load * 2.);
        assert_eq!(split.utilization_percent, load * 2.);
    }
}
