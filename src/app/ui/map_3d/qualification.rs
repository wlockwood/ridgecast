//! Synthetic CPU workload. These timings exclude GPU rendering, presentation
//! and worker scheduling and must never fill native qualification fields.
use super::*;
use crate::{
    graph::{models::NodeProfile, routing::MeshNetwork},
    jobs::HexCell,
    map::scene_3d::{
        coverage::{CoverageIndex, CoverageTile},
        network::StrokeGeometry,
        terrain::TileKey,
    },
};
use std::{sync::atomic::AtomicBool, time::Instant};

#[test]
fn release_qualification_scene_cpu() {
    let tile = TileKey {
        zoom: 13,
        x: 2309,
        y: 2994,
    };
    let camera = SceneCamera::new(ViewAnchor {
        center: tile.point([0.5, 0.5]),
        zoom: 13.0,
    });
    let mut mesh = MeshNetwork::new();
    let mut sites = vec![];
    for i in 0..145 {
        let point = tile.point([
            0.08 + f64::from(i % 15) * 0.06,
            0.14 + f64::from(i / 15) * 0.08,
        ]);
        mesh.add_node(NodeProfile {
            id: i + 1,
            lat: point.lat,
            lon: point.lon,
            ..Default::default()
        });
        sites.push(geo_to_world(point, 0.0));
    }
    let cells = (0..4292)
        .map(|i| {
            let polygon = [(0, 0), (1, 0), (1, 1), (0, 1)]
                .map(|(dx, dy)| {
                    let p =
                        tile.point([f64::from(i % 74 + dx) / 74., f64::from(i / 74 + dy) / 58.]);
                    (p.lat, p.lon)
                })
                .to_vec();
            HexCell {
                polygon,
                color_rgba: (90, 100, 120, 220),
                snr_db: 8.,
                unavailable_offline: false,
                best_unit: None,
            }
        })
        .collect::<Vec<_>>();
    let cancel = AtomicBool::new(false);
    let index = CoverageIndex::build(&cells, &cancel).unwrap();
    let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(960., 600.));
    let mut samples = vec![];
    for frame_id in 0..20 {
        let start = Instant::now();
        let frame = camera.frame(viewport, 2., [1920, 1200], frame_id).unwrap();
        assert_eq!(scene_sites_in_view(&mesh, &[], &frame).len(), 145);
        let mut geometry = StrokeGeometry::new(&frame);
        for i in 0..526_u32 {
            let source = i % 145;
            let target = (source + 6 + i / 145) % 145;
            geometry.add_link(
                &frame,
                [sites[source as usize], sites[target as usize]],
                [2., 2.],
                [
                    egui::Stroke::new(4., egui::Color32::BLACK),
                    egui::Stroke::new(2., egui::Color32::WHITE),
                ],
                SceneTarget::Link {
                    source: source + 1,
                    target: target + 1,
                },
            );
        }
        let (strokes, _, targets) = geometry.finish();
        assert!(strokes.is_some());
        assert_eq!(targets.len(), 526);
        let Some(CoverageTile::Mask(mask)) = index.rasterize(&cells, tile, 512, &cancel) else {
            panic!("Missing synthetic coverage mask");
        };
        assert_eq!(mask.ordinal([0.001, 0.001]), Some(0));
        assert_eq!(mask.ordinal([0.999, 0.999]), Some(4291));
        samples.push(start.elapsed());
    }
    samples.sort_unstable();
    let canceled = AtomicBool::new(true);
    assert!(index.rasterize(&cells, tile, 512, &canceled).is_none());
    eprintln!(
        "scene-145-526-4292-v1 CPU only, 20 geometry and mask rebuilds, p95 {:?}",
        samples[18]
    );
}
