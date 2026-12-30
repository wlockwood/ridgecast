use super::*;
use crate::{
    analysis::viewshed,
    engine::{download_tracker, terrain::GeoPoint},
    headless::*,
};

#[test]
fn offline_starters_solve_links_coverage_and_viewshed_without_download_admission() {
    let _guard = download_tracker::TestOfflineScope::new();
    let ctx = JobContext::standalone("starter", "offline test");
    for scenario in Scenario::ALL {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("starter");
        assert!(
            scenario
                .materialize(&root, || Err("cancelled".into()))
                .is_err()
        );
        assert!(!root.exists());
        let Pack {
            mesh,
            terrain,
            land,
        } = scenario.materialize(&root, || Ok(())).unwrap();
        assert!(terrain.config().downloads_offline);
        assert!(download_tracker::begin_download().is_none());
        let clutter = mesh
            .config
            .coverage_workspace
            .as_ref()
            .unwrap()
            .land_cover
            .clone();
        let engine = Engine::for_profile_tests(
            &root,
            terrain.clone(),
            land.clone(),
            Default::default(),
            clutter.clone(),
        );
        let sessions = SessionStore::new();
        let id = sessions.open(&root.join("network.ridgecast")).unwrap();
        let found = links::run_solve(&engine, &sessions, &id, &ctx).unwrap();
        assert!(found.two_way_pairs > 0, "{scenario:?} {found:?}");
        let cells = sessions
            .with(&id, |s| {
                let request = CoverageRequest::from_project(s).unwrap();
                coverage::run_coverage(&engine, s, &request, &ctx)
                    .unwrap()
                    .0
                    .covered_cells
            })
            .unwrap();
        assert!(cells > 0, "{scenario:?}");
        let options = viewshed::Options {
            land_cover: true,
            radius_m: 1600.,
            radius_cells: 16,
            ..viewshed::Options::at(GeoPoint {
                lat: 43.5,
                lon: -78.5,
            })
        };
        let view = viewshed::Sources {
            terrain: &terrain,
            land: &land,
            network: &mesh,
            catalog: &[],
            clutter: &clutter,
            propagation: &Default::default(),
        }
        .compute(options, &false.into())
        .unwrap();
        assert!(view.horizon_deg.iter().any(Option::is_some));
        assert!(download_tracker::begin_download().is_none());
        eprintln!("{scenario:?} {} pairs {cells} covered", found.two_way_pairs);
    }
}

/// Alternate the run order and keep receiver, radio count, raster inputs and
/// coordinates identical. Separate cache roots prevent a warm legacy result
/// from being mistaken for a fresh solve of the explicit radios.
#[test]
fn carrier_overhead_on_matched_sites() {
    use std::time::Instant;
    if std::env::var_os("RIDGECAST_BENCH").is_none() {
        return;
    }
    let _guard = download_tracker::TestOfflineScope::new();
    let ctx = JobContext::standalone("radio", "offline timing");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("starter");
    let Pack {
        mesh,
        terrain,
        land,
    } = Scenario::Urban.materialize(&root, || Ok(())).unwrap();
    let clutter = mesh
        .config
        .coverage_workspace
        .as_ref()
        .unwrap()
        .land_cover
        .clone();
    let mut samples = [
        [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
        [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
    ];
    let mut expected = None;
    for round in 0..12 {
        for lane in 0..2 {
            let group = (round + lane) % 2;
            let engine = Engine::for_profile_tests(
                &dir.path().join(format!("study{round}-{lane}")),
                terrain.clone(),
                land.clone(),
                Default::default(),
                clutter.clone(),
            );
            let sessions = SessionStore::new();
            let id = sessions.open(&root.join("network.ridgecast")).unwrap();
            sessions
                .with_mut(&id, |s| {
                    for n in mesh
                        .nodes()
                        .filter(|n| n.node_type != crate::graph::models::NodeType::Marker)
                    {
                        let mut node = n.clone();
                        node.radio = Default::default();
                        if group == 1 {
                            node.radio.site = n.radio.site;
                            node.radio.frequency_hz =
                                Some((mesh.frequency_mhz * 1e6).round() as u64);
                        }
                        s.mesh.update_node(node.id, node);
                    }
                })
                .unwrap();
            for run in 0..2 {
                let start = Instant::now();
                let found = links::run_solve(&engine, &sessions, &id, &ctx).unwrap();
                let links_ms = start.elapsed().as_secs_f64() * 1000.;
                let start = Instant::now();
                let cells = sessions
                    .with(&id, |s| {
                        let request = CoverageRequest::from_project(s).unwrap();
                        coverage::run_coverage(&engine, s, &request, &ctx)
                            .unwrap()
                            .0
                            .covered_cells
                    })
                    .unwrap();
                let coverage_ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(
                    *expected.get_or_insert((found.two_way_pairs, cells)),
                    (found.two_way_pairs, cells)
                );
                if round >= 2 {
                    samples[group][2 * run].push(links_ms);
                    samples[group][2 * run + 1].push(coverage_ms);
                }
            }
        }
    }
    for (group, times) in samples.iter_mut().enumerate() {
        let median = times.each_mut().map(|v| {
            v.sort_by(f64::total_cmp);
            (v[4] + v[5]) / 2.
        });
        eprintln!(
            "Radio bench explicit={group} pairs/cells {expected:?} cold links/coverage then repeat (ms) {median:.3?}"
        );
    }
}
