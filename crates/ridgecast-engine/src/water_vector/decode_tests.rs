use super::*;
use std::cell::Cell;
use std::sync::atomic::AtomicUsize;

fn varint(mut value: u64, output: &mut Vec<u8>) {
    while value >= 128 {
        output.push(value as u8 | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

fn scalar(field: u32, value: u64, output: &mut Vec<u8>) {
    varint(u64::from(field) << 3, output);
    varint(value, output);
}

fn message(field: u32, bytes: &[u8], output: &mut Vec<u8>) {
    varint((u64::from(field) << 3) | 2, output);
    varint(bytes.len() as u64, output);
    output.extend_from_slice(bytes);
}

fn geometry(rings: &[&[[i32; 2]]]) -> Vec<u32> {
    let mut words = Vec::new();
    let mut cursor = [0; 2];
    for ring in rings {
        words.push(9);
        for (index, point) in ring.iter().enumerate() {
            if index == 1 {
                words.push(((ring.len() as u32 - 1) << 3) | 2);
            }
            for axis in 0..2 {
                let delta = point[axis] - cursor[axis];
                words.push(((delta << 1) ^ (delta >> 31)) as u32);
            }
            cursor = *point;
        }
        words.push(15);
    }
    words
}

fn feature(kind: u64, words: &[u32], packed: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    scalar(3, kind, &mut bytes);
    if packed {
        let mut geometry = Vec::new();
        for &word in words {
            varint(u64::from(word), &mut geometry);
        }
        message(4, &geometry, &mut bytes);
    } else {
        for &word in words {
            scalar(4, u64::from(word), &mut bytes);
        }
    }
    bytes
}

fn layer(name: &str, extent: u64, features: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    scalar(15, 2, &mut bytes);
    message(1, name.as_bytes(), &mut bytes);
    for feature in features {
        message(2, feature, &mut bytes);
    }
    scalar(5, extent, &mut bytes);
    bytes
}

fn tile(layers: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for layer in layers {
        message(3, layer, &mut bytes);
    }
    bytes
}

fn water(rings: &[&[[i32; 2]]]) -> Vec<u8> {
    tile(&[layer("water", 8, &[feature(3, &geometry(rings), true)])])
}

fn coverage(bytes: &[u8], rect: [f64; 4], width: usize, height: usize) -> Vec<f32> {
    decode(bytes, &|| false)
        .unwrap()
        .rasterize(rect, width, height, &AtomicUsize::new(7), 7)
        .unwrap()
}

#[test]
fn island_hole_survives_decoding_and_rasterization() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let island = [[2, 2], [2, 6], [6, 6], [6, 2]];
    assert_eq!(
        coverage(&water(&[&outer, &island]), [0.0, 0.0, 1.0, 1.0], 4, 4),
        vec![
            1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0,
        ]
    );
}

#[test]
fn overlapping_features_fill_their_union_once() {
    let west = [[0, 0], [6, 0], [6, 8], [0, 8]];
    let east = [[2, 0], [8, 0], [8, 8], [2, 8]];
    let bytes = tile(&[layer(
        "water",
        8,
        &[
            feature(3, &geometry(&[&west]), true),
            feature(3, &geometry(&[&east]), true),
        ],
    )]);
    assert_eq!(coverage(&bytes, [0.0, 0.0, 1.0, 1.0], 4, 2), vec![1.0; 8]);
}

#[test]
fn multipolygon_cursor_continues_across_exterior_rings() {
    let west = [[0, 0], [2, 0], [2, 8], [0, 8]];
    let east = [[6, 0], [8, 0], [8, 8], [6, 8]];
    assert_eq!(
        coverage(&water(&[&west, &east]), [0.0, 0.0, 1.0, 1.0], 4, 1),
        vec![1.0, 0.0, 0.0, 1.0]
    );
}

#[test]
fn river_area_is_water_without_inventing_width_for_a_waterway() {
    let river = [[3, 0], [5, 0], [5, 8], [3, 8]];
    let line = feature(2, &[9, 0, 8, 10, 16, 0], true);
    let bytes = tile(&[
        layer(
            "water",
            8,
            &[feature(3, &geometry(&[&river]), true), line.clone()],
        ),
        layer("waterway", 8, &[line]),
    ]);
    assert_eq!(
        coverage(&bytes, [0.0, 0.0, 1.0, 1.0], 4, 1),
        vec![0.0, 0.5, 0.5, 0.0]
    );
    let bytes = tile(&[layer(
        "waterway",
        8,
        &[feature(3, &geometry(&[&river]), true)],
    )]);
    assert_eq!(coverage(&bytes, [0.0, 0.0, 1.0, 1.0], 4, 1), vec![0.0; 4]);
}

#[test]
fn valid_empty_water_and_absent_water_layers_return_authoritative_zero_coverage() {
    for name in ["water", "landcover"] {
        let bytes = tile(&[layer(name, 4096, &[])]);
        assert_eq!(coverage(&bytes, [0.0, 0.0, 1.0, 1.0], 2, 2), vec![0.0; 4]);
    }
}

#[test]
fn packed_and_unpacked_geometry_have_the_same_fractional_shoreline() {
    let rectangle = [[0, 0], [5, 0], [5, 8], [0, 8]];
    for packed in [true, false] {
        let bytes = tile(&[layer(
            "water",
            8,
            &[feature(3, &geometry(&[&rectangle]), packed)],
        )]);
        assert_eq!(
            coverage(&bytes, [0.0, 0.0, 1.0, 1.0], 4, 1),
            vec![1.0, 1.0, 0.5, 0.0]
        );
    }
}

#[test]
fn parent_crop_rasterizes_geometry_at_the_child_resolution() {
    let river = [[5, 0], [6, 0], [6, 8], [5, 8]];
    assert_eq!(
        coverage(&water(&[&river]), [0.5, 0.0, 0.75, 1.0], 4, 1),
        vec![0.0, 0.0, 1.0, 1.0]
    );
}

#[test]
fn buffered_adjacent_tiles_produce_the_same_continuous_shoreline() {
    // The same diagonal shoreline in two adjacent tile coordinate systems.
    let west = [[-8, -2], [16, 10], [-8, 16]];
    let east = [[-16, -2], [8, 10], [-16, 16]];
    let continuous = coverage(&water(&[&west]), [0.0, 0.0, 2.0, 1.0], 4, 2);
    let west = coverage(&water(&[&west]), [0.0, 0.0, 1.0, 1.0], 2, 2);
    let east = coverage(&water(&[&east]), [0.0, 0.0, 1.0, 1.0], 2, 2);
    assert_eq!(west, vec![0.25, 0.0, 1.0, 0.75]);
    assert_eq!(east, vec![0.0, 0.0, 0.25, 0.0]);
    assert_eq!(continuous, vec![0.25, 0.0, 0.0, 0.0, 1.0, 0.75, 0.25, 0.0]);
}

#[test]
fn malformed_protobuf_is_rejected_instead_of_becoming_empty_water() {
    let cases: &[&[u8]] = &[
        &[],
        &[0],
        &[0x1a, 0x80],
        &[0x1a, 4, 0x0a, 5, b'w'],
        &[0x1b],
        &[0x80; 10],
        &[0x1a, 1, 0],
    ];
    for bytes in cases {
        assert!(decode(bytes, &|| false).is_err(), "accepted {bytes:?}");
    }
}

#[test]
fn malformed_polygon_commands_are_rejected() {
    let cases: &[&[u32]] = &[
        &[],
        &[17, 0, 0, 0, 0],
        &[9, 0],
        &[9, 0, 0, 10, 2, 0, 15],
        &[9, 0, 0, 18, 2, 0, 0, 0, 15],
        &[9, 0, 0, 18, 2, 0, 1, 0, 15],
        &[9, 0, 0, 18, 2, 0, 0, 2, 23],
        &[9, u32::MAX, 0, 18, 2, 0, 0, 2, 15],
        &[9, 0, 0, 18, 2, 0, 2, 0, 15],
    ];
    for words in cases {
        let bytes = tile(&[layer("water", 8, &[feature(3, words, true)])]);
        assert!(decode(&bytes, &|| false).is_err(), "accepted {words:?}");
    }
}

#[test]
fn duplicate_layers_and_invalid_water_metadata_are_rejected() {
    assert!(
        decode(
            &tile(&[layer("water", 8, &[]), layer("water", 8, &[])]),
            &|| false
        )
        .is_err()
    );
    for extent in [0, 1_000_001, u64::from(u32::MAX) + 1] {
        assert!(decode(&tile(&[layer("water", extent, &[])]), &|| false).is_err());
    }
    let mut invalid = layer("water", 8, &[]);
    scalar(15, 1, &mut invalid);
    assert!(decode(&tile(&[invalid]), &|| false).is_err());
}

#[test]
fn hole_leaving_its_exterior_is_rejected() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let hole = [[2, 2], [2, 6], [12, 6], [12, 2]];
    assert!(decode(&water(&[&outer, &hole]), &|| false).is_err());
}

#[test]
fn hole_crossing_a_concave_exterior_with_all_vertices_inside_is_rejected() {
    let outer = [
        [0, 0],
        [8, 0],
        [8, 8],
        [5, 8],
        [5, 2],
        [3, 2],
        [3, 8],
        [0, 8],
    ];
    let hole = [[1, 3], [1, 6], [7, 6], [7, 3]];
    assert!(decode(&water(&[&outer, &hole]), &|| false).is_err());
}

#[test]
fn crossing_island_holes_are_rejected() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let west = [[1, 1], [1, 5], [5, 5], [5, 1]];
    let east = [[6, 3], [4, 3], [4, 7], [6, 7]];
    assert!(decode(&water(&[&outer, &west, &east]), &|| false).is_err());
}

#[test]
fn self_intersecting_exterior_with_positive_area_is_rejected() {
    let bow = [[0, 0], [8, 8], [0, 8], [6, 0]];
    assert!(decode(&water(&[&bow]), &|| false).is_err());
}

#[test]
fn polygon_backtracking_over_an_adjacent_edge_is_rejected() {
    let ring = [[0, 0], [8, 0], [4, 0], [4, 8], [0, 8]];
    assert!(decode(&water(&[&ring]), &|| false).is_err());
}

#[test]
fn nested_island_holes_are_rejected_in_either_order() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let small = [[3, 3], [3, 5], [5, 5], [5, 3]];
    let large = [[2, 2], [2, 6], [6, 6], [6, 2]];
    for holes in [[&small, &large], [&large, &small]] {
        assert!(decode(&water(&[&outer, holes[0], holes[1]]), &|| false).is_err());
    }
}

#[test]
fn quantized_provider_hole_touch_renders_without_certifying_placement() {
    // Exact integer coordinates extracted from OpenFreeMap's
    // planet/20261004_113936_pt/12/655/1430.pbf, feature 0. Its complete
    // five-vertex hole touches the exterior at (3950, 1836). The selected
    // exterior vertices preserve both incident edges and enclose the hole.
    let outer = [
        [3948, 1836],
        [3950, 1836],
        [3953, 1832],
        [3852, 1745],
        [3925, 1748],
        [4069, 1875],
        [4160, 2038],
        [526, 4096],
    ];
    let hole = [
        [3950, 1836],
        [3979, 1837],
        [3979, 1834],
        [3976, 1834],
        [3976, 1836],
    ];
    let bytes = tile(&[layer(
        "water",
        4096,
        &[feature(3, &geometry(&[&outer, &hole]), true)],
    )]);
    let decoded =
        decode(&bytes, &|| false).expect("quantized endpoint touch must retain vector detail");
    let rect = |rect: [f64; 4]| rect.map(|value| value / 4096.0);
    let cancel = AtomicUsize::new(0);
    assert_eq!(
        decoded.rasterize(rect([3976.25, 1834.25, 3978.75, 1835.75]), 2, 2, &cancel, 0),
        Some(vec![0.0; 4])
    );
    assert_eq!(
        decoded.rasterize(rect([3990.0, 1900.0, 4000.0, 1910.0]), 2, 2, &cancel, 0),
        Some(vec![1.0; 4])
    );
    assert!(
        !decoded.polygons[0].covers_rectangle(rect([3990.0, 1900.0, 4000.0, 1910.0]), &|| false)
    );
}

#[test]
fn endpoint_touching_islands_render_without_certifying_placement() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let first = [[1, 1], [1, 3], [3, 3], [3, 1]];
    let second = [[3, 3], [3, 5], [5, 5], [5, 3]];
    let decoded = decode(&water(&[&outer, &first, &second]), &|| false).unwrap();
    let coverage = |rect| decoded.rasterize(rect, 1, 1, &AtomicUsize::new(0), 0);
    assert_eq!(coverage([0.18, 0.18, 0.33, 0.33]), Some(vec![0.0]));
    assert_eq!(coverage([0.40, 0.40, 0.59, 0.59]), Some(vec![0.0]));
    let open_water = [0.70, 0.70, 0.85, 0.85];
    assert_eq!(coverage(open_water), Some(vec![1.0]));
    assert!(!decoded.polygons[0].covers_rectangle(open_water, &|| false));
}

#[test]
fn islands_crossing_at_shared_vertices_are_rejected() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let first = [[2, 6], [6, 6], [6, 2], [4, 2], [2, 2], [2, 4]];
    let second = [[1, 4], [2, 4], [4, 3], [4, 2], [4, 1], [1, 1]];
    assert!(decode(&water(&[&outer, &first, &second]), &|| false).is_err());
}

#[test]
fn hole_crossing_at_shared_exterior_vertices_is_rejected() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let hole = [[0, 0], [-2, 4], [0, 8], [2, 4]];
    assert!(decode(&water(&[&outer, &hole]), &|| false).is_err());
}

#[test]
fn positive_length_hole_boundary_overlap_is_rejected() {
    let outer = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let hole = [[0, 2], [0, 6], [4, 6], [4, 2]];
    assert!(decode(&water(&[&outer, &hole]), &|| false).is_err());
}

#[test]
fn malformed_nonwater_metadata_is_rejected_before_authoritative_empty_coverage() {
    let mut missing_version = Vec::new();
    message(1, b"landcover", &mut missing_version);
    scalar(5, 8, &mut missing_version);
    assert!(decode(&tile(&[missing_version]), &|| false).is_err());
}

#[test]
fn geometry_vertex_limit_is_shared_by_features() {
    let square = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let feature = feature(3, &geometry(&[&square]), true);
    let features = vec![feature; MAX_VERTICES / 5 + 1];
    assert!(decode(&tile(&[layer("water", 8, &features)]), &|| false).is_err());
}

#[test]
fn pathological_topology_work_is_bounded_before_publication() {
    // A valid, heavily subdivided rectangle forces many overlapping sweep
    // intervals. Exhausting the validation budget must retain fallback data.
    let mut ring = Vec::new();
    for y in 0..5000 {
        ring.push([0, y]);
    }
    for y in (0..5000).rev() {
        ring.push([1, y]);
    }
    ring.reverse();
    let result = decode(&water(&[&ring]), &|| false);
    assert!(matches!(result, Err(ref error) if error == "MVT topology limit"));
}

#[test]
fn topology_validation_can_cancel_before_exhausting_its_work_limit() {
    let mut ring = Vec::new();
    for y in 0..5000 {
        ring.push([1, y]);
    }
    for y in (0..5000).rev() {
        ring.push([0, y]);
    }
    let checkpoints = Cell::new(0);
    let result = decode(&water(&[&ring]), &|| {
        let count = checkpoints.get();
        checkpoints.set(count + 1);
        count >= 100
    });
    assert!(matches!(result, Err(ref error) if error == "Canceled"));
}

#[test]
fn oversized_command_count_is_rejected_before_reading_coordinates() {
    let bytes = tile(&[layer(
        "water",
        8,
        &[feature(
            3,
            &[9, 0, 0, (((MAX_VERTICES + 1) as u32) << 3) | 2],
            true,
        )],
    )]);
    assert!(decode(&bytes, &|| false).is_err());
}

#[test]
fn decode_honors_cancellation_before_publishing_geometry() {
    let square = [[0, 0], [8, 0], [8, 8], [0, 8]];
    let bytes = water(&[&square]);
    for cancel_after in [0, 1, 3, 5] {
        let checkpoints = Cell::new(0);
        let result = decode(&bytes, &|| {
            let count = checkpoints.get();
            checkpoints.set(count + 1);
            count >= cancel_after
        });
        assert!(matches!(result, Err(ref error) if error == "Canceled"));
    }
}
