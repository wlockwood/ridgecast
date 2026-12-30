use super::*;
use crate::basemap::BaseMap;
use crate::headless::CoverageId;
use crate::jobs::{BestUnitCoverage, CoverageNodeMargin, CoverageNodeSummary};
use std::io::Read as _;

/// Two sites, each owning half of a patch of square cells.
fn artifact(merge_mode: CoverageMergeMode) -> CoverageArtifact {
    let nodes: std::sync::Arc<[CoverageNodeSummary]> = [(1, "West <Ridge>"), (2, "East Peak")]
        .map(|(id, name)| CoverageNodeSummary {
            id,
            name: name.into(),
        })
        .into();
    let cells = (0..20)
        .flat_map(|row| (0..40).map(move |column| (row, column)))
        .map(|(row, column)| {
            let (lat, lon) = (
                47.0 + f64::from(row) * 0.002,
                -122.0 + f64::from(column) * 0.002,
            );
            let owner = u32::from(column >= 20);
            HexCell {
                polygon: vec![
                    (lat, lon),
                    (lat, lon + 0.002),
                    (lat + 0.002, lon + 0.002),
                    (lat + 0.002, lon),
                ],
                color_rgba: if owner == 0 {
                    (200, 0, 200, 255)
                } else {
                    (0, 200, 200, 255)
                },
                snr_db: 25.0,
                unavailable_offline: false,
                best_unit: Some(BestUnitCoverage {
                    nodes: nodes.clone(),
                    winner_index: owner,
                    margins: vec![CoverageNodeMargin {
                        node_index: owner,
                        fade_margin_db: 25.0,
                    }],
                    directional_margins: Vec::new(),
                }),
            }
        })
        .collect();
    CoverageArtifact {
        id: CoverageId::placeholder(),
        session_id: serde_json::from_value("test".into()).unwrap(),
        cells,
        resolution_m: 200.0,
        range_m: 5_000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: 0.0,
        merge_mode,
        node_ids: vec![1, 2],
        created_unix: 0,
        bounds: None,
        provenance: None,
    }
}

fn context() -> MapContext {
    let site = |id, name: &str, lon| MapSite {
        id: Some(id),
        name: name.into(),
        lat: 47.02,
        lon,
    };
    MapContext {
        sites: vec![
            site(1, "West <Ridge>", -121.98),
            site(2, "East Peak", -121.94),
        ],
        links: vec![[(47.02, -121.98), (47.02, -121.94)]],
        notes: Vec::new(),
    }
}

fn style() -> MapStyle {
    MapStyle {
        basemap: BaseMap::None,
        long_side_px: 800,
        title: "Test <network>".into(),
        links: true,
        ..Default::default()
    }
}

#[test]
fn every_map_format_is_written_with_site_names_and_layers() {
    let directory = tempfile::tempdir().unwrap();
    let [png, jpeg, kmz, html] =
        ["m.png", "m.jpg", "m.kmz", "m.html"].map(|name| directory.path().join(name));
    let artifact = artifact(CoverageMergeMode::BestUnit);
    write_maps(
        &artifact,
        &context(),
        &style(),
        MapOutputs {
            png: Some(&png),
            jpeg: Some(&jpeg),
            kmz: Some(&kmz),
            html: Some(&html),
        },
    )
    .unwrap();

    let picture = image::open(&png).unwrap().to_rgba8();
    assert_eq!(picture.width().max(picture.height()), 800);
    // A cell away from every label shows its owner's colour over the blank map.
    let pixel = picture.get_pixel(picture.width() * 9 / 10, picture.height() / 4);
    assert!(pixel[1] > pixel[0] && pixel[2] > pixel[0], "{pixel:?}");
    assert!(image::open(&jpeg).is_ok());

    let mut archive = zip::ZipArchive::new(std::fs::File::open(&kmz).unwrap()).unwrap();
    for name in [
        "files/coverage.png",
        "files/site_0.png",
        "files/site_1.png",
        "files/legend.png",
    ] {
        assert!(archive.by_name(name).is_ok(), "{name}");
    }
    let mut kml = String::new();
    archive
        .by_name("doc.kml")
        .unwrap()
        .read_to_string(&mut kml)
        .unwrap();
    assert!(kml.contains("West &lt;Ridge&gt;"));
    assert!(kml.contains("<LineString>"));

    let page = std::fs::read_to_string(&html).unwrap();
    assert!(page.contains("<title>Test &lt;network&gt;</title>"));
    assert!(page.contains("West \\u003cRidge\\u003e"));
    assert!(!page.contains("West <Ridge>"));
}

#[test]
fn legends_follow_the_merge_mode() {
    let labels = |mode| {
        legend(&artifact(mode))
            .into_iter()
            .map(|entry| entry.label)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(CoverageMergeMode::BestUnit),
        ["East Peak", "West <Ridge>"]
    );
    assert_eq!(
        labels(CoverageMergeMode::MaxFadeMargin),
        [
            "Good (≥ 20 dB)",
            "Fair (10 to 20 dB)",
            "Marginal (0 to 10 dB)"
        ]
    );
}

#[test]
fn nothing_visible_and_out_of_range_styles_are_refused() {
    let mut blank = artifact(CoverageMergeMode::MaxFadeMargin);
    for cell in &mut blank.cells {
        cell.color_rgba.3 = 0;
    }
    let none = MapOutputs::default();
    assert!(write_maps(&blank, &context(), &style(), none).is_err());
    let full = artifact(CoverageMergeMode::MaxFadeMargin);
    for bad in [
        MapStyle {
            opacity: 0.0,
            ..style()
        },
        MapStyle {
            long_side_px: 100,
            ..style()
        },
    ] {
        assert!(write_maps(&full, &context(), &bad, none).is_err());
    }
}
