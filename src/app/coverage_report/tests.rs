use super::*;
use crate::jobs::{BestUnitCoverage, CoverageNodeMargin};

fn source(nodes: Arc<[CoverageNodeSummary]>) -> CoverageReportSource {
    CoverageReportSource {
        version: 7,
        positions: nodes
            .iter()
            .map(|_| Some(walkers::Position::new(-122.33, 47.6)))
            .collect(),
        nodes,
        mode: CoverageMode::TwoWayCoverage,
        minimum_margin_db: 5.0,
        frequency_mhz: 915.0,
        grid_resolution_m: 500.0,
        use_per_node_margins: true,
        facts: CoverageRunFacts {
            all_sites: false,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            colors: crate::coverage_bands::CoverageColorScale {
                good: 20.0,
                fair: 10.0,
                marginal: 5.0,
                smooth: false,
            },
            cutoff_db: 5.0,
            propagation_model: "ITM / Longley-Rice",
            algorithm: "Vertex Grid",
            backend: "CPU",
            clutter: "On",
            test_radio_label: "Custom test radio",
            test_radio_rf: vec![("TX power", "22 dBm".into())],
            test_radio_height: "0.91 m above ground".into(),
        },
        outcome: CoverageOutcome::default(),
        duration_ms: None,
    }
}

fn cell(
    lon: f64,
    nodes: &Arc<[CoverageNodeSummary]>,
    margins: &[(u32, f32)],
    unavailable_offline: bool,
) -> HexCell {
    HexCell {
        polygon: vec![
            (0.0, lon),
            (0.0, lon + 0.01),
            (0.01, lon + 0.01),
            (0.01, lon),
        ],
        color_rgba: (0, 0, 0, 0),
        snr_db: 20.0,
        unavailable_offline,
        best_unit: Some(BestUnitCoverage {
            nodes: nodes.clone(),
            winner_index: 0,
            margins: margins
                .iter()
                .map(|&(node_index, fade_margin_db)| CoverageNodeMargin {
                    node_index,
                    fade_margin_db,
                })
                .collect(),
            directional_margins: Vec::new(),
        }),
    }
}

fn node(id: u32, name: &str) -> CoverageNodeSummary {
    CoverageNodeSummary {
        id,
        name: name.into(),
    }
}

#[test]
fn coverage_report_credits_every_qualifying_node_and_keeps_zero_coverage_rows() {
    let nodes = Arc::from([node(10, "Alpha"), node(20, "Bravo"), node(30, "Charlie")]);
    let cells = [
        cell(0.0, &nodes, &[(0, 20.0), (1, 5.0), (2, 4.99)], false),
        cell(0.02, &nodes, &[(1, 20.0)], false),
        cell(0.04, &nodes, &[(2, 20.0)], true),
    ];

    let mut samples = 0;
    let report = CoverageReport::build(
        &source(nodes),
        &cells,
        |_, lon| {
            samples += 1;
            (lon < 0.01).then_some(100.0)
        },
        &CancellationToken::default(),
    )
    .unwrap();

    assert_eq!(samples, 2);
    assert!(report.has_unavailable_cells);
    let [bravo, alpha, charlie] = report.rows(Ranking::Area).collect::<Vec<_>>()[..] else {
        panic!("expected three nodes");
    };
    assert_eq!(
        (bravo.node.name.as_str(), alpha.node.name.as_str()),
        ("Bravo", "Alpha")
    );
    assert!((bravo.area_km2 - 2.47).abs() < 0.02);
    assert!((alpha.area_km2 - 1.24).abs() < 0.02);
    assert_eq!(alpha.population(), bravo.population());
    assert!(!alpha.population_is_partial());
    assert!(bravo.population_is_partial());
    assert_eq!(charlie.area_km2, 0.0);
    assert_eq!(charlie.population(), Some(0.0));
}

#[test]
fn population_ranking_preserves_missing_samples_and_genuine_zero() {
    let nodes = Arc::from([node(1, "Missing"), node(2, "Zero"), node(3, "People")]);
    let cells = [
        cell(0.0, &nodes, &[(0, 10.0)], false),
        cell(0.02, &nodes, &[(1, 10.0)], false),
        cell(0.04, &nodes, &[(2, 10.0)], false),
    ];
    let report = CoverageReport::build(
        &source(nodes),
        &cells,
        |_, lon| {
            if lon < 0.01 {
                None
            } else if lon < 0.03 {
                Some(0.0)
            } else {
                Some(500.0)
            }
        },
        &CancellationToken::default(),
    )
    .unwrap();
    let values = report
        .rows(Ranking::Population)
        .map(CoverageReportRow::population)
        .collect::<Vec<_>>();
    assert!((values[0].unwrap() - 618.0).abs() < 3.0);
    assert_eq!(&values[1..], &[Some(0.0), None]);
}

#[test]
fn report_export_uses_custom_headings_and_escapes_markup() {
    let nodes = Arc::from([node(1, "<script>")]);
    let mut source = source(nodes);
    source.facts.cutoff_db = 3.0;
    source.outcome.unavailable_paths = 12;
    let report =
        CoverageReport::build(&source, &[], |_, _| None, &CancellationToken::default()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manager = crate::map::tiles::MapManager::new(
        eframe::egui::Context::default(),
        Some(cache.path().to_owned()),
        crate::basemap::BaseMap::None,
    );
    let headings = ReportHeadings {
        title: "North & West".into(),
        columns: [
            "Position".into(),
            "Radio <site>".into(),
            "Land".into(),
            "Residents".into(),
        ],
    };
    let html = report
        .html(
            &headings,
            Ranking::Population,
            crate::app::units::UnitSystem::Metric,
            true,
            ReportBasemap::capture(&manager, true),
        )
        .unwrap();
    assert!(html.contains("<h1>North &amp; West</h1>"));
    assert!(html.contains("Radio &lt;site&gt;"));
    assert!(html.contains("Residents"));
    let table = html.find("<table>").unwrap();
    let settings = html.find("<h2>Run settings</h2>").unwrap();
    assert!(html[..table].contains("Run 7 · Selected radios · 1 radio evaluated"));
    assert!(
        html[..table].contains(
            "Two-way at 915 MHz. Rankings count cells with at least 5 dB of fade margin."
        )
    );
    assert!(html[..table].contains("Missing terrain for 12 path evaluations."));
    let map = html.find("<figure class=\"locations\">").unwrap();
    assert!(html[table..map].contains("api=1&amp;query=47.6%2C-122.33"));
    assert!(html.find("</table>").unwrap() < map);
    assert!(map < settings);
    assert!(html[map..settings].contains("data:image/png;base64,iVBOR"));
    assert!(html[settings..].contains("<dt>Coverage cutoff</dt><dd>3 dB</dd>"));
    assert!(html[settings..].contains("<dt>Algorithm</dt><dd>Vertex Grid</dd>"));
    assert!(html[settings..].contains("<dt>Backend</dt><dd>CPU</dd>"));
    assert!(html[settings..].contains("<h3>Custom test radio</h3>"));
    assert!(html[settings..].contains("<dt>Antenna height</dt><dd>0.91 m above ground</dd>"));
    assert!(html.contains("Saved from an earlier coverage calculation."));
    assert!(html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>"));
}

#[test]
fn a_single_radio_can_use_coverage_without_per_node_margins() {
    let nodes = Arc::from([node(7, "Solo")]);
    let mut source = source(nodes);
    source.mode = CoverageMode::TxCoverage;
    source.use_per_node_margins = false;
    let mut strong = cell(0.0, &source.nodes, &[], false);
    strong.best_unit = None;
    let mut weak = cell(0.02, &source.nodes, &[], false);
    weak.best_unit = None;
    weak.snr_db = 1.0;
    assert!(source.supports_report());
    let report = CoverageReport::build(
        &source,
        &[strong, weak],
        |_, _| None,
        &CancellationToken::default(),
    )
    .unwrap();
    let row = report.rows(Ranking::Area).next().unwrap();
    assert!((row.area_km2 - 1.24).abs() < 0.02);
    assert_eq!(row.population(), None);
}

#[test]
fn service_coverage_provenance_pins_the_accepted_contributors_and_mode() {
    let run = source(Arc::from([
        CoverageNodeSummary {
            id: 41,
            name: "A".into(),
        },
        CoverageNodeSummary {
            id: 7,
            name: "B".into(),
        },
    ]));
    let metadata = run.run_metadata();
    let source = metadata.service_source();
    assert_eq!(source.version, 7);
    assert_eq!(source.mode, CoverageMode::TwoWayCoverage);
    assert_eq!(source.merge, CoverageMergeMode::MaxFadeMargin);
    assert_eq!(&*source.contributors, &[41, 7]);
    use crate::app::coverage_workspace::full_rf_source_is_current;
    assert!(full_rf_source_is_current(source.version, 7, true, false));
    assert!(!full_rf_source_is_current(source.version, 8, true, false));
    assert!(!full_rf_source_is_current(source.version, 7, false, false));
    assert!(!full_rf_source_is_current(source.version, 7, true, true));
}

#[test]
fn unique_comparison_restores_selection_or_all_sites_when_leaving_advanced() {
    use crate::app::coverage_workspace::CoverageSelection;
    use CoverageMergeMode::{MaxFadeMargin, UniqueCoverage};

    let mut mesh = crate::graph::routing::MeshNetwork::new();
    for id in [7, 23] {
        mesh.add_node(crate::graph::models::NodeProfile {
            id,
            ..Default::default()
        });
    }
    let selected = std::collections::HashSet::from([7]);
    let selection = CoverageSelection {
        radios: 1,
        selected_node_count: 1,
        amateur_locations: 0,
    };
    let unique = selection.effective(UniqueCoverage, true);
    let basic = selection.effective(UniqueCoverage, false);
    assert_eq!(unique, UniqueCoverage);
    assert_eq!(basic, MaxFadeMargin);
    let mut run = source(Arc::from([node(7, "Target"), node(23, "Comparison")]));
    run.facts.merge_mode = unique;
    assert!(
        run.comparison_contributors(&mesh, basic, &selected)
            .is_none(),
        "the normal selection command must drop the extra comparison radio"
    );

    run.facts.all_sites = true;
    run.facts.merge_mode = MaxFadeMargin;
    for merge in [unique, basic] {
        let (radios, all_sites) = run
            .comparison_contributors(&mesh, merge, &selected)
            .unwrap();
        assert!(all_sites);
        assert_eq!(
            radios.iter().map(|node| node.id).collect::<Vec<_>>(),
            [7, 23]
        );
        run.facts.merge_mode = merge;
    }
}

#[test]
fn service_coverage_comparison_keeps_full_run_with_candidate_rows_selected() {
    let mut mesh = crate::graph::routing::MeshNetwork::new();
    let mut run = source(
        [41, 7, 23]
            .into_iter()
            .map(|id| {
                mesh.add_node(crate::graph::models::NodeProfile {
                    id,
                    ..Default::default()
                });
                CoverageNodeSummary {
                    id,
                    name: format!("Radio {id}"),
                }
            })
            .collect(),
    );
    run.facts.all_sites = true;
    for merge in [
        CoverageMergeMode::BestUnit,
        CoverageMergeMode::Redundancy,
        CoverageMergeMode::UniqueCoverage,
        CoverageMergeMode::MaxFadeMargin,
    ] {
        let selected = if merge == CoverageMergeMode::UniqueCoverage {
            std::collections::HashSet::from([7])
        } else {
            std::collections::HashSet::from([7, 23])
        };
        let (contributors, all_sites) = run
            .comparison_contributors(&mesh, merge, &selected)
            .unwrap();
        assert!(all_sites);
        assert_eq!(
            contributors.iter().map(|node| node.id).collect::<Vec<_>>(),
            [41, 7, 23]
        );
        run.facts.merge_mode = merge;
    }
}
