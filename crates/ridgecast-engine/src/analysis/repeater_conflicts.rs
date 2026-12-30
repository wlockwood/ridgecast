//! Co-channel screening from retained, per-site directional evidence.
//! Aggregate map color and the winning site's ID cannot establish overlap.
use super::{
    jobs::{AnalysisError, CancellationToken},
    snapshot::{NetworkSnapshot, NodeIx},
};
use crate::{
    graph::{models::NodeId, repeater::Access, routing::MeshNetwork},
    jobs::HexCell,
};
use std::collections::{BTreeMap, HashMap};

pub struct Conflicts {
    pub rows: Vec<Conflict>,
    pub repeaters: usize,
    pub comparisons: usize,
    pub distance_checks: usize,
    pub fallback_km: f64,
    pub frequency_mhz: f64,
    pub margin_db: f32,
}

pub struct Conflict {
    pub sites: [NodeIx; 2],
    pub ids: [NodeId; 2],
    pub output: bool,
    pub channel_hz: u64,
    pub access: [Access; 2],
    pub distance_km: f64,
    /// One common cell is sufficient. None means a proximity warning only.
    pub shared_cell: Option<usize>,
}

#[derive(Default)]
struct Footprint {
    observed: bool,
    positive: Vec<usize>,
}

struct Site {
    id: NodeId,
    position: (f64, f64),
    access: Access,
    footprint: [Footprint; 2],
}

fn limit(message: &str) -> AnalysisError {
    AnalysisError::InvalidInput(format!("Repeater Conflicts: {message}"))
}

fn footprints(
    sites: &mut HashMap<NodeIx, Site>,
    cells: &[HexCell],
    threshold: f32,
    cancel: &CancellationToken,
) -> Result<(), AnalysisError> {
    let index = sites
        .iter()
        .map(|(&ix, s)| (s.id, ix))
        .collect::<HashMap<_, _>>();
    let mut stored = 0;
    for (cell_ix, cell) in cells.iter().enumerate() {
        cancel.check()?;
        if cell.unavailable_offline {
            continue;
        }
        let Some(data) = &cell.best_unit else {
            continue;
        };
        for margin in &data.directional_margins {
            cancel.check()?;
            let Some(site) = data
                .nodes
                .get(margin.node_index as usize)
                .and_then(|n| index.get(&n.id))
                .and_then(|ix| sites.get_mut(ix))
            else {
                continue;
            };
            for (footprint, value) in site
                .footprint
                .iter_mut()
                .zip([margin.rx_margin_db, margin.tx_margin_db])
            {
                if let Some(db) = value.filter(|v| v.is_finite()) {
                    footprint.observed = true;
                    if db >= threshold && footprint.positive.last() != Some(&cell_ix) {
                        stored += 1;
                        if stored > 8_000_000 {
                            return Err(limit(
                                "more than eight million qualifying site cells. Reduce the grid or active sites.",
                            ));
                        }
                        footprint.positive.push(cell_ix);
                    }
                }
            }
        }
    }
    Ok(())
}

// Lists are in cell traversal order. Limit total work on dense, co-channel
// projects even when every pair has disjoint but large footprints.
fn intersect(
    a: &[usize],
    b: &[usize],
    work: &mut usize,
    cancel: &CancellationToken,
) -> Result<Option<usize>, AnalysisError> {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        cancel.check()?;
        *work += 1;
        if *work > 50_000_000 {
            return Err(limit(
                "coverage comparison budget exceeded. Reduce the grid or active sites.",
            ));
        }
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => return Ok(Some(a[i])),
        }
    }
    Ok(None)
}

pub fn analyze(
    mesh: &MeshNetwork,
    snapshot: &NetworkSnapshot,
    cells: &[HexCell],
    margin_db: f32,
    fallback_km: f64,
    cancel: &CancellationToken,
) -> Result<Conflicts, AnalysisError> {
    cancel.check()?;
    if !margin_db.is_finite() || !(0.1..=2000.).contains(&fallback_km) {
        return Err(limit("invalid margin or fallback distance."));
    }
    let mut groups = BTreeMap::<(bool, u64), Vec<NodeIx>>::new();
    let mut sites = HashMap::new();
    for node in snapshot.nodes.iter() {
        cancel.check()?;
        let Some(profile) = mesh.get_node(node.project_id) else {
            continue;
        };
        let Some(channel) = profile.repeater_record(mesh).or_else(|| {
            profile
                .radio
                .frequency_hz
                .map(|hz| crate::graph::repeater::Repeater {
                    input_hz: hz,
                    output_hz: hz,
                    access: profile.radio.access.unwrap_or_default(),
                })
        }) else {
            continue;
        };
        channel.validate().map_err(AnalysisError::InvalidInput)?;
        if !(-90.0..=90.).contains(&profile.lat) || !(-180.0..=180.).contains(&profile.lon) {
            return Err(limit("invalid repeater location."));
        }
        for (output, hz) in [(true, channel.output_hz), (false, channel.input_hz)] {
            groups.entry((output, hz)).or_default().push(node.ix);
        }
        sites.insert(
            node.ix,
            Site {
                id: node.project_id,
                position: (profile.lat, profile.lon),
                access: channel.access,
                footprint: Default::default(),
            },
        );
    }
    if sites.len() < 2 {
        return Err(limit("assign records to at least two active repeaters."));
    }
    let mut report = Conflicts {
        rows: Vec::new(),
        repeaters: sites.len(),
        comparisons: 0,
        distance_checks: 0,
        fallback_km,
        frequency_mhz: mesh.frequency_mhz,
        margin_db,
    };
    groups.retain(|_, group| group.len() >= 2);
    if groups.is_empty() {
        return Ok(report);
    }
    for group in groups.values() {
        let count = group.len();
        report.comparisons += count * (count - 1) / 2;
        if report.comparisons > 50_000 {
            return Err(limit(
                "more than 50,000 co-channel pairs. Reduce the active repeater set.",
            ));
        }
    }
    footprints(&mut sites, cells, margin_db, cancel)?;
    let mut work = 0;
    for ((output, channel_hz), group) in groups {
        for (i, &left) in group.iter().enumerate() {
            for &right in &group[i + 1..] {
                cancel.check()?;
                let (a, b) = (&sites[&left], &sites[&right]);
                let distance_km = crate::engine::terrain::haversine_distance_m(
                    a.position.0,
                    a.position.1,
                    b.position.0,
                    b.position.1,
                ) / 1000.;
                let (fa, fb) = (&a.footprint[output as usize], &b.footprint[output as usize]);
                let shared_cell = if fa.observed && fb.observed {
                    let Some(cell) = intersect(&fa.positive, &fb.positive, &mut work, cancel)?
                    else {
                        continue;
                    };
                    Some(cell)
                } else {
                    report.distance_checks += 1;
                    if distance_km > fallback_km {
                        continue;
                    }
                    None
                };
                report.rows.push(Conflict {
                    sites: [left, right],
                    ids: [a.id, b.id],
                    output,
                    channel_hz,
                    access: [a.access, b.access],
                    distance_km,
                    shared_cell,
                });
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis::{
            builder::{SnapshotOptions, build_snapshot},
            jobs::CancellationToken,
        },
        graph::{models::NodeProfile, repeater::Repeater},
        jobs::{BestUnitCoverage, CoverageNodeDirectionalMargins, CoverageNodeSummary},
    };
    #[test]
    fn coverage_overrides_distance_per_direction_and_compares_tones() {
        let mut mesh = MeshNetwork::new();
        for (id, lon, access) in [
            (3, 179.99, Access::Ctcss(1000)),
            (7, -179.99, Access::Ctcss(885)),
        ] {
            mesh.add_node(NodeProfile {
                id,
                lon,
                repeater: Some(Repeater {
                    output_hz: 440000000,
                    input_hz: 445000000,
                    access,
                }),
                ..Default::default()
            });
        }
        let (graph, _) = build_snapshot(&mesh, &SnapshotOptions::default());
        let cancel = CancellationToken::default();
        let run = |cells: &[HexCell], km| analyze(&mesh, &graph, cells, 0., km, &cancel);
        assert_eq!(run(&[], 5.).unwrap().rows.len(), 2);
        assert!(run(&[], 1.).unwrap().rows.is_empty());
        let cell = HexCell {
            polygon: vec![],
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.,
            unavailable_offline: false,
            best_unit: Some(BestUnitCoverage {
                nodes: [7, 3]
                    .map(|id| CoverageNodeSummary {
                        id,
                        name: String::new(),
                    })
                    .into(),
                winner_index: 0,
                margins: vec![],
                directional_margins: (0..2)
                    .map(|node_index| CoverageNodeDirectionalMargins {
                        node_index,
                        tx_margin_db: Some(2.),
                        rx_margin_db: Some(if node_index == 0 { -2. } else { 3. }),
                    })
                    .collect(),
            }),
        };
        let report = run(std::slice::from_ref(&cell), 5.).unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.distance_checks, 0);
        assert_eq!(report.rows[0].shared_cell, Some(0));
        assert!(report.rows[0].output);
        assert!(!report.rows[0].access[0].shared(report.rows[0].access[1]));
        assert_eq!(run(&[cell], 1.).unwrap().rows.len(), 1);
        assert!(Access::Open.shared(Access::Dcs(23)));
        cancel.cancel();
        assert!(matches!(run(&[], 5.), Err(AnalysisError::Canceled)));
    }
}
