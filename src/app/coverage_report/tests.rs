use super::*;
use crate::jobs::{BestUnitCoverage, CoverageNodeMargin};

fn source(nodes: Arc<[CoverageNodeSummary]>) -> CoverageReportSource {
    CoverageReportSource {
        version: 7,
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
            solver: "ITM Longley-Rice · Vertex Grid · CPU".into(),
            test_radio: "Custom test radio · TX power 22 dBm".into(),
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
    let report = CoverageReport::build(
        &source(nodes),
        &[],
        |_, _| None,
        &CancellationToken::default(),
    )
    .unwrap();
    let headings = ReportHeadings {
        title: "North & West".into(),
        columns: [
            "Position".into(),
            "Radio <site>".into(),
            "Land".into(),
            "Residents".into(),
        ],
    };
    let html = report.html(
        &headings,
        Ranking::Population,
        crate::app::units::UnitSystem::Metric,
        true,
    );
    assert!(html.contains("<h1>North &amp; West</h1>"));
    assert!(html.contains("Radio &lt;site&gt;"));
    assert!(html.contains("Residents"));
    assert!(html.contains("Vertex Grid · CPU"));
    assert!(html.contains("Custom test radio"));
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
