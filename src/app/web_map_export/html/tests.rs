use base64::Engine as _;
use image::ImageEncoder as _;
use serde_json::Value;

use super::super::model::{
    WebCoverageLegendEntry, WebCoverageSummary, WebDirection, WebPair, WebSite,
};
use super::super::profile::{WebProfile, WebProfileDirection};
use super::*;

const HOSTILE_NAME: &str = r#"West </script><img src=x onerror="window.bad=1"> & α"#;

fn fixture_site(id: u32, name: &str, position: [f64; 2], enabled: bool) -> WebSite {
    WebSite {
        id,
        name: name.into(),
        position,
        kind: "Repeater",
        enabled,
        antenna_height_m: Some(12.0),
        height_reference: Some("Above ground"),
        tx_power_dbm: Some(27.0),
        rx_sensitivity_dbm: Some(-110.0),
        antenna_gain_dbi: Some(2.0),
        fields: [("Shared field".into(), "Included value".into())].into(),
    }
}

fn fixture_model() -> WebMapModel {
    let stored = |source_id, target_id, margin| WebDirection {
        source_id,
        target_id,
        path_loss_db: Some(134.0),
        snr_db: Some(margin),
        rsl_dbm: Some(-110.0 + margin),
        model: "Synthetic result".into(),
    };
    WebMapModel {
        schema_version: 1,
        title: "Cedar Valley — browser fixture".into(),
        bounds: [[-0.22, -0.16], [0.22, 0.16]],
        sites: vec![
            fixture_site(1, HOSTILE_NAME, [-0.13, 0.04], true),
            fixture_site(2, "East", [0.07, 0.04], true),
            fixture_site(3, "South", [0.11, -0.10], false),
        ],
        pairs: vec![
            WebPair {
                key: PairKey { a: 1, b: 2 },
                lines: vec![[[-0.13, 0.04], [0.07, 0.04]]],
                distance_m: 22_239.0,
                directions: vec![
                    stored(1, 2, 14.5),
                    WebDirection {
                        model: "Alternate synthetic model".into(),
                        ..stored(1, 2, 8.5)
                    },
                    stored(2, 1, 6.5),
                ],
            },
            WebPair {
                key: PairKey { a: 2, b: 3 },
                lines: vec![[[0.07, 0.04], [0.11, -0.10]]],
                distance_m: 16_190.0,
                directions: vec![stored(2, 3, 4.0)],
            },
        ],
        initial_site: None,
        coverage: None,
        notices: vec!["Synthetic RidgeCast map for browser verification.".into()],
    }
}

fn fixture_profile() -> WebProfileStatus {
    let prepared = |source_id, target_id, margin| WebProfileDirection {
        source_id,
        target_id,
        path_loss_db: Some(129.0),
        rsl_dbm: Some(-116.0 + margin),
        snr_db: Some(margin),
        reference_level_dbm: Some(-116.0),
        clutter_loss_db: Some(4.0),
        reason: None,
    };
    WebProfileStatus::available(WebProfile {
        distance_m: vec![0.0, 5_000.0, 10_000.0, 22_239.0],
        terrain_m: vec![40.0, 48.0, 41.0, 55.0],
        surface_m: vec![40.0, 55.0, 48.0, 55.0],
        ray_m: vec![52.0, 56.0, 61.0, 67.0],
        fresnel_lower_m: vec![52.0, 42.0, 43.0, 67.0],
        fresnel_upper_m: vec![52.0, 70.0, 79.0, 67.0],
        fresnel_60_lower_m: vec![52.0, 47.6, 50.2, 67.0],
        direct_ray_clear: Some(true),
        minimum_clearance_ratio: Some(0.07),
        provenance: "Synthetic terrain".into(),
        prepared_unix_seconds: Some(1_795_604_400),
        preparation_ms: 120,
        directions: [prepared(1, 2, 16.0), prepared(2, 1, 10.0)],
    })
}

fn fixture_raster() -> CoverageImage {
    let pixels = [
        21, 160, 92, 200, 140, 80, 200, 180, 21, 160, 92, 200, 0, 0, 0, 0,
    ];
    fixture_layer(None, &pixels)
}

fn fixture_layer(site_id: Option<u32>, pixels: &[u8; 16]) -> CoverageImage {
    let width = 2;
    let height = 2;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(pixels, width, height, image::ExtendedColorType::Rgba8)
        .unwrap();
    CoverageImage {
        site_id,
        png,
        width,
        height,
        corners: [[-0.15, 0.01], [0.15, 0.01], [0.15, -0.13], [-0.15, -0.13]],
    }
}

fn encode(model: &WebMapModel, images: &[CoverageImage]) -> String {
    let mut bytes = Vec::new();
    write_html(
        &mut bytes,
        model,
        images,
        &[],
        None,
        &ExportControl::default(),
    )
    .unwrap();
    String::from_utf8(bytes).unwrap()
}

fn payload(html: &str) -> &str {
    html.split_once("<script id=\"export-data\" type=\"application/json\">")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0
}

fn aggregate_fixture() -> super::super::CoverageInput {
    use crate::jobs::{BestUnitCoverage, CoverageNodeMargin, CoverageNodeSummary, HexCell};
    let mut source = super::super::model::coverage_fixture(Vec::new(), 30.0);
    source.metadata.description = format!("private-radio-Q75 {HOSTILE_NAME}");
    source.metadata.contributors = vec![
        CoverageNodeSummary {
            id: 958_427_601,
            name: "private-site-Q71".into(),
        },
        CoverageNodeSummary {
            id: 958_427_602,
            name: "private-site-Q72".into(),
        },
    ]
    .into();
    for (index, margin) in [27.92873, 15.0, 7.0, 5.0, 0.0].into_iter().enumerate() {
        source.cells.push(HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(index as i32, 0, 30.0).to_vec(),
            color_rgba: (123, 231, 153, 255),
            snr_db: margin,
            unavailable_offline: index == 4,
            best_unit: Some(BestUnitCoverage {
                nodes: source.metadata.contributors.clone(),
                winner_index: 1,
                margins: vec![CoverageNodeMargin {
                    node_index: 1,
                    fade_margin_db: 27.92873,
                }],
                directional_margins: vec![],
            }),
        });
    }
    source
}

#[test]
fn web_map_aggregate_privacy() {
    use super::super::aggregate::{AggregateOptions, aggregate_payload};
    let source = aggregate_fixture();
    let aggregate = aggregate_payload(
        &source,
        &AggregateOptions::default(),
        &ExportControl::default(),
    )
    .unwrap();
    let decoded_payload = serde_json::to_string(&aggregate).unwrap();
    let canaries = [
        "private-site-Q71",
        "private-site-Q72",
        "958427601",
        "958427602",
        "private-radio-Q75",
        "27.92873",
        "winner_index",
        "margins",
        "onerror",
    ];
    assert!(canaries.iter().all(|s| !decoded_payload.contains(*s)));
    let data: Value = serde_json::from_str(&decoded_payload).unwrap();
    let cells = data["cells"].as_array().unwrap();
    assert_eq!(
        cells
            .iter()
            .map(|cell| cell["band"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["Good", "Fair", "Marginal", "Poor", "Unknown"]
    );
    assert_eq!(data["units"], "dB");
}

fn isolated_aggregate_export() {
    use super::super::{
        AggregateOptions, GoogleMapsCredentials, WebMapExportError, WebMapOptions, WebMapSourceKey,
        export, prepare_preview,
    };
    use crate::graph::models::{DirectedLink, NodeProfile};
    use std::sync::Arc;

    // Keep the desktop's storage and network policy isolated from other tests.
    const CHILD: &str = "RIDGECAST_AGGREGATE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .args([
                "--exact",
                "app::web_map_export::html::tests::web_map_aggregate_privacy_export",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let root = std::env::current_dir().unwrap();
    assert_eq!(
        root,
        std::path::PathBuf::from(std::env::var_os(CHILD).unwrap())
    );
    assert!(root.starts_with(std::env::temp_dir()));
    crate::shared_config::TEST_STORAGE
        .set(root.join("cache"))
        .unwrap();
    std::fs::write(
        "terrain_config.json",
        serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let mut app = crate::app::RidgeCastApp::prepare_test_desktop(&egui::Context::default());
    app.stop_calculations();
    app.mesh = crate::graph::routing::MeshNetwork::new();
    app.mesh
        .config
        .vector_overlays
        .push(crate::vector_layers::VectorOverlay {
            source_path: Some("private-layer-Q76.geojson".into()),
            ..Default::default()
        });
    app.current_network_path = Some("private-project-Q77.rcast".into());
    app.coverage_settings.test_node.name = "private-radio-Q75".into();
    app.profile.status = "private-profile-Q78".into();
    let source = Arc::new(aggregate_fixture());
    for node in source.metadata.contributors.iter() {
        app.mesh.add_node(NodeProfile {
            id: node.id,
            name: format!("{} {HOSTILE_NAME}", node.name),
            enabled: true,
            lat: 11.753926,
            lon: -35.957214,
            attributes: [("private-field-Q73".into(), "private-attribute-Q74".into())].into(),
            ..Default::default()
        });
    }
    app.mesh.add_link(DirectedLink {
        source_id: 958_427_601,
        target_id: 958_427_602,
        snr_db: 22.635917,
        path_loss_db: 92.0,
        rsl_dbm: -100.0,
        receiver_noise: None,
        provenance: Default::default(),
    });
    app.selection.selected_nodes = [958_427_601].into();
    let canaries = [
        "private-site-Q71",
        "private-site-Q72",
        "958427601",
        "958427602",
        "private-field-Q73",
        "private-attribute-Q74",
        "private-radio-Q75",
        "private-layer-Q76",
        "private-project-Q77",
        "private-profile-Q78",
        "private-key-Q79",
        "private-secret-Q80",
        "11.753926",
        "-35.957214",
        "22.635917",
        "27.92873",
        "window.bad=1",
    ];
    let path = root.join("coverage.html");
    for (remote_background, fixture) in [
        (false, "RIDGECAST_BROWSER_AGGREGATE_FIXTURE"),
        (true, "RIDGECAST_BROWSER_AGGREGATE_REMOTE_FIXTURE"),
    ] {
        let options = WebMapOptions {
            aggregate: Some(AggregateOptions { remote_background }),
            include_coverage: false,
            include_profiles: true,
            custom_fields: ["private-field-Q73".into()].into(),
            ..Default::default()
        };
        let key = WebMapSourceKey::capture(&app, &options);
        let mut capture = options.capture(&app, &key, Some(Arc::clone(&source)));
        let control = ExportControl::default();
        let preview = prepare_preview(&mut capture, &options, &control).unwrap();
        assert_eq!(
            preview.site_count + preview.link_count + preview.pair_count,
            0
        );
        assert_eq!(preview.coverage_cells, 5);
        assert!(
            preview.site_labels.is_empty()
                && preview.custom_fields.is_empty()
                && preview.coverage_contributors.is_empty()
        );
        let credentials = GoogleMapsCredentials {
            api_key: "private-key-Q79".into(),
            signing_secret: "private-secret-Q80".into(),
            satellite: true,
        };
        let result = export(
            &capture,
            &options,
            Some(credentials),
            path.clone(),
            &control,
            |_, _, _| {},
            || Ok(()),
        )
        .unwrap();
        let html = std::fs::read_to_string(&path).unwrap();
        assert_eq!(result.bytes, html.len() as u64);
        assert_eq!(result.bytes, preview.estimated_max_bytes);
        let data: Value = serde_json::from_str(payload(&html)).unwrap();
        assert_eq!(data.as_object().unwrap().len(), 1);
        assert_eq!(data["aggregate"]["remote_background"], remote_background);
        let decoded_payload = data.to_string();
        assert!(canaries.iter().all(|s| !decoded_payload.contains(*s)));
        assert!(
            canaries
                .iter()
                .all(|s| !html.contains(s)
                    && !preview.aggregate_summary.as_ref().unwrap().contains(s))
        );
        if let Some(destination) = std::env::var_os(fixture) {
            std::fs::copy(&path, destination).unwrap();
        }
        std::fs::write(&path, "older export").unwrap();
        let missing = options.capture(&app, &key, None);
        assert!(matches!(
            export(
                &missing,
                &options,
                None,
                path.clone(),
                &control,
                |_, _, _| {},
                || panic!("missing coverage must not reach staging")
            ),
            Err(WebMapExportError::Failed(_))
        ));
        let canceled = export(
            &capture,
            &options,
            None,
            path.clone(),
            &control,
            |message, _, _| {
                if message.starts_with("Writing") {
                    control.cancel();
                }
            },
            || panic!("canceled export must not reach staging"),
        );
        assert!(matches!(canceled, Err(WebMapExportError::Canceled)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "older export");
    }
    crate::app::ui::web_map_export::tests::verify_staged_publication(&mut app, source, &path);

    // Calculate fresh coverage with a warm local DEM and real radios.
    use ridgecast_engine::headless::{Engine, EngineOptions, NetworkAccess, Session, SessionId};
    let engine = Engine::new(EngineOptions {
        workspace: Some(root.clone()),
        cache_dir: Some(root.join("coverage-fixture")),
        access: NetworkAccess::Offline,
        ..Default::default()
    })
    .unwrap();
    let mut session = Session {
        id: SessionId::from_client_string("web-map"),
        origin: None,
        dirty: false,
        migrated_on_load: false,
        solve_generation: 0,
        mesh: crate::graph::routing::MeshNetwork::new(),
    };
    crate::analysis::fixtures::service_report_network(&mut session, &engine);
    app.mesh = session.mesh;
    app.terrain_manager = engine.terrain().clone();
    app.land_cover_manager = engine.land_cover().clone();
    app.population_manager = engine.population().clone();
    app.land_cover_config = engine.land_cover_config();
    app.land_cover_manager.data_revision();
    app.radio_settings.propagation_settings = engine.propagation();
    app.coverage_settings.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
    app.coverage_settings.range_m = 1000.;
    app.coverage_settings.hex_resolution_m = 100.;
    let options = WebMapOptions {
        aggregate: Some(Default::default()),
        ..Default::default()
    };
    let key = WebMapSourceKey::capture(&app, &options);
    let mut capture = options.capture(&app, &key, None);
    let fresh = prepare_preview(&mut capture, &options, &ExportControl::default()).unwrap();
    assert!(fresh.coverage_cells > 0);
    assert!(fresh.prepared_coverage.is_some());
    crate::app::ui::web_map_export::tests::verify_aggregate_preview_retry_limit(&mut app);
}

#[test]
fn web_map_aggregate_privacy_export() {
    isolated_aggregate_export();
}

#[test]
fn web_map_aggregate_checks_geometry_cutoff_limits_and_cancellation() {
    use super::super::{WebMapExportError, aggregate::aggregate_payload};
    let mut source = aggregate_fixture();
    let control = ExportControl::default();
    let prepare = |source: &_| aggregate_payload(source, &Default::default(), &control);
    source.fade_threshold_db = 28.0;
    source.cells[4]
        .polygon
        .iter_mut()
        .for_each(|point| point.1 += 180.0 - 0.00264);
    let map = prepare(&source).unwrap();
    assert_eq!(map.cells.len(), 1);
    assert_eq!(map.cells[0].band, "Unknown");
    assert!(map.bounds[0][0] > 179.99 && map.bounds[1][0] > 180.0 && map.bounds[1][0] < 180.01);
    source.cells.pop();
    assert!(matches!(
        prepare(&source),
        Err(WebMapExportError::Failed(_))
    ));
    source.cells[0].snr_db = f64::NAN;
    assert_eq!(prepare(&source).unwrap().cells[0].band, "Unknown");
    source.cells[0].polygon.clear();
    assert!(matches!(
        prepare(&source),
        Err(WebMapExportError::Failed(_))
    ));
    let mut cell = source.cells.pop().unwrap();
    cell.best_unit = None;
    cell.unavailable_offline = true;
    source.cells = vec![cell; 100_001];
    assert!(matches!(prepare(&source), Err(WebMapExportError::Limit(_))));
    source.cells.pop();
    let map = prepare(&source).unwrap();
    let start = std::time::Instant::now();
    assert!(matches!(
        super::super::write_aggregate_limited(std::io::sink(), &map, &control),
        Err(WebMapExportError::Limit(_))
    ));
    eprintln!("100,000 cell byte limit check {:?}", start.elapsed());

    struct StopAfterChunk<'a> {
        control: &'a ExportControl,
        started: Option<std::time::Instant>,
        bytes: usize,
    }
    impl std::io::Write for StopAfterChunk<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes += bytes.len();
            if self.bytes > 262_144 {
                self.started = Some(std::time::Instant::now());
                self.control.cancel();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = StopAfterChunk {
        control: &control,
        started: None,
        bytes: 0,
    };
    assert!(matches!(
        super::super::write_aggregate_limited(&mut writer, &map, &control),
        Err(WebMapExportError::Canceled)
    ));
    eprintln!(
        "Mid-serialization cancellation {:?}",
        writer.started.unwrap().elapsed()
    );
    assert!(matches!(prepare(&source), Err(WebMapExportError::Canceled)));
}

#[test]
fn web_map_html_embeds_only_selected_fields() {
    let html = encode(&fixture_model(), &[]);
    let document: Value = serde_json::from_str(payload(&html)).unwrap();
    assert_eq!(
        document["model"]["sites"][0]["fields"],
        serde_json::json!({ "Shared field": "Included value" })
    );
    assert!(document["model"]["sites"][0].get("attributes").is_none());
    assert!(document["profiles"].as_array().unwrap().is_empty());
    assert!(document["google_preview"].is_null());
}

#[test]
fn web_map_html_preserves_script_delimiters_as_data() {
    let html = encode(&fixture_model(), &[]);
    assert!(!html.contains(HOSTILE_NAME));
    assert!(!payload(&html).contains(['<', '>', '&']));
    assert!(payload(&html).contains(r"\u003c/script\u003e"));
    let document: Value = serde_json::from_str(payload(&html)).unwrap();
    assert_eq!(document["model"]["sites"][0]["name"], HOSTILE_NAME);
}

#[test]
fn web_map_html_embeds_raster_and_accounts_for_fixed_bytes() {
    let raster = fixture_raster();
    let html = encode(&fixture_model(), std::slice::from_ref(&raster));
    let document: Value = serde_json::from_str(payload(&html)).unwrap();
    let image = &document["images"][0];
    assert_eq!(image["corners"], serde_json::json!(raster.corners));
    assert_eq!(
        STANDARD.decode(image["png"].as_str().unwrap()).unwrap(),
        raster.png
    );
    // The end of the image array and the JSON close brace are included in the fixed parts.
    assert_eq!(
        html.len() as u64 - fixed_html_bytes(),
        (payload(&html).len()
            - r#"{"model":"#.len()
            - BEGIN_IMAGES.len()
            - BEGIN_PROFILES.len()
            - BEGIN_GOOGLE.len()
            - 1) as u64
    );
}

#[test]
#[ignore = "writes a synthetic artifact for tools/test-web-map-export.mjs"]
fn write_browser_fixture() {
    if std::env::var_os("RIDGECAST_BROWSER_AGGREGATE_FIXTURE").is_some() {
        isolated_aggregate_export();
    }
    let path = std::env::var_os("RIDGECAST_BROWSER_FIXTURE").expect("fixture destination");
    let mut model = fixture_model();
    model.coverage = Some(WebCoverageSummary {
        description: "Two-way coverage · Best serving site · 915 MHz · Synthetic radio".into(),
        direction_label: "Two-way",
        grid_resolution_m: 30.0,
        unavailable_paths: 2,
        surface_fallback_radios: 0,
        visible_cells: 3,
        contributors: vec![HOSTILE_NAME.into(), "East".into()],
        legend: vec![
            WebCoverageLegendEntry {
                label: HOSTILE_NAME.into(),
                rgba: [21, 160, 92, 200],
            },
            WebCoverageLegendEntry {
                label: "Terrain unavailable".into(),
                rgba: [140, 80, 200, 180],
            },
        ],
        fade_legend: vec![WebCoverageLegendEntry {
            label: "Good ≥ 20.0 dB".into(),
            rgba: [21, 160, 92, 200],
        }],
    });
    let profiles = [
        (PairKey { a: 1, b: 2 }, fixture_profile()),
        (
            PairKey { a: 2, b: 3 },
            WebProfileStatus::Unavailable {
                reason: "Terrain samples unavailable for this path.".into(),
            },
        ),
    ];
    let raster = [
        fixture_raster(),
        fixture_layer(
            Some(1),
            &[0, 220, 50, 255, 0, 0, 0, 0, 0, 220, 50, 255, 0, 0, 0, 0],
        ),
        fixture_layer(
            Some(2),
            &[0, 0, 0, 0, 240, 170, 40, 255, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
    ];
    let write_fixture = |path, preview| {
        let file = std::fs::File::create(path).unwrap();
        write_html(
            std::io::BufWriter::new(file),
            &model,
            &raster,
            &profiles,
            preview,
            &ExportControl::default(),
        )
        .unwrap();
    };
    write_fixture(path, None);
    let Some(path) = std::env::var_os("RIDGECAST_BROWSER_GOOGLE_FIXTURE") else {
        return;
    };
    let google_preview = GoogleStaticPreview::build(
        model.bounds,
        &super::super::GoogleMapsCredentials {
            api_key: "fixture_key".into(),
            signing_secret: "Zml4dHVyZS1zZWNyZXQ=".into(),
            satellite: false,
        },
    )
    .unwrap();
    write_fixture(path, Some(&google_preview));
}
