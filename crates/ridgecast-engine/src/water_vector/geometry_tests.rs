use super::*;

fn rectangle(rect: [f64; 4]) -> Polygon {
    Polygon::new(vec![
        [rect[0], rect[1]],
        [rect[2], rect[1]],
        [rect[2], rect[3]],
        [rect[0], rect[3]],
        [rect[0], rect[1]],
    ])
}

fn rasterize(polygons: Vec<Polygon>, width: usize, height: usize) -> Vec<f32> {
    VectorTile {
        polygons,
        ..Default::default()
    }
    .rasterize([0.0, 0.0, 1.0, 1.0], width, height, &AtomicUsize::new(0), 0)
    .unwrap()
}

#[test]
fn vertical_shoreline_preserves_exact_fractional_pixel_width() {
    assert_eq!(
        rasterize(vec![rectangle([0.0, 0.0, 0.3, 1.0])], 2, 1),
        vec![0.6, 0.0]
    );
}

#[test]
fn horizontal_shoreline_uses_four_pixel_subrows() {
    assert_eq!(
        rasterize(vec![rectangle([0.0, 0.0, 1.0, 0.375])], 1, 2),
        vec![0.75, 0.0]
    );
}

#[test]
fn diagonal_shoreline_preserves_fractional_coverage() {
    let triangle = Polygon::new(vec![[0.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]]);
    assert_eq!(rasterize(vec![triangle], 2, 2), vec![0.5, 0.0, 1.0, 0.5]);
}

#[test]
fn separate_water_feature_can_cover_an_island_in_another_feature() {
    let mut outer = rectangle([0.0, 0.0, 1.0, 1.0]);
    outer
        .rings
        .push(rectangle([0.25, 0.25, 0.75, 0.75]).rings.remove(0));
    let second = rectangle([0.25, 0.25, 0.5, 0.75]);
    assert_eq!(
        rasterize(vec![outer, second], 4, 4),
        vec![
            1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0,
        ]
    );
}

#[test]
fn coverage_does_not_double_count_duplicate_polygons() {
    assert_eq!(
        rasterize(
            vec![
                rectangle([0.0, 0.0, 0.625, 1.0]),
                rectangle([0.0, 0.0, 0.625, 1.0])
            ],
            4,
            1
        ),
        vec![1.0, 1.0, 0.5, 0.0]
    );
}

#[test]
fn footprint_certification_rejects_a_tiny_island_without_sampling_it_away() {
    let mut lake = rectangle([0.0, 0.0, 1.0, 1.0]);
    lake.rings
        .push(rectangle([0.1, 0.1, 0.101, 0.101]).rings.remove(0));
    assert!(!lake.covers_rectangle([0.05, 0.05, 0.95, 0.95], &|| false));
    assert!(lake.covers_rectangle([0.2, 0.2, 0.8, 0.8], &|| false));
    assert!(!lake.covers_rectangle([0.1, 0.1, 0.1005, 0.1005], &|| false));
}

#[test]
fn footprint_certification_rejects_a_concave_shoreline_between_land_corners() {
    let lake = Polygon::new(vec![
        [0.0, 0.0],
        [1.0, 0.0],
        [1.0, 1.0],
        [0.6, 1.0],
        [0.6, 0.2],
        [0.4, 0.2],
        [0.4, 1.0],
        [0.0, 1.0],
        [0.0, 0.0],
    ]);
    assert!(!lake.covers_rectangle([0.1, 0.1, 0.9, 0.9], &|| false));
    assert!(lake.covers_rectangle([0.1, 0.1, 0.3, 0.9], &|| false));
}

#[test]
fn shoreline_on_footprint_border_does_not_disqualify_its_water_interior() {
    let lake = rectangle([0.0, 0.0, 1.0, 1.0]);
    assert!(lake.covers_rectangle([0.0, 0.0, 1.0, 1.0], &|| false));
    assert!(!lake.covers_rectangle([-0.1, 0.0, 1.0, 1.0], &|| false));
}

#[test]
fn canceled_geometry_never_certifies_a_water_footprint() {
    let lake = rectangle([0.0, 0.0, 1.0, 1.0]);
    assert_eq!(lake.contains_cancellable([0.5, 0.5], &|| true), None);
    assert!(!lake.covers_rectangle([0.2, 0.2, 0.8, 0.8], &|| true));
    let tile = VectorTile {
        polygons: vec![lake],
        ..Default::default()
    };
    assert!(
        tile.rasterize([0.0, 0.0, 1.0, 1.0], 2, 2, &AtomicUsize::new(1), 0)
            .is_none()
    );
}

#[test]
fn raster_allocation_and_empty_rectangles_are_bounded() {
    let tile = VectorTile::default();
    let cancel = AtomicUsize::new(0);
    for (rect, width, height) in [
        ([0.0, 0.0, 1.0, 1.0], 0, 1),
        ([0.0, 0.0, 1.0, 1.0], usize::MAX, 2),
        ([0.0, 0.0, 1.0, 1.0], 16_777_217, 1),
        ([0.0, 0.0, 0.0, 1.0], 1, 1),
        ([0.0, 1.0, 1.0, 0.0], 1, 1),
    ] {
        assert!(tile.rasterize(rect, width, height, &cancel, 0).is_none());
    }
}
