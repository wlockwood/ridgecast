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
    let path = std::env::var_os("RIDGECAST_BROWSER_FIXTURE").expect("fixture destination");
    let mut model = fixture_model();
    model.coverage = Some(WebCoverageSummary {
        description: "Two-way coverage · Best serving site · 915 MHz · Synthetic radio".into(),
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
