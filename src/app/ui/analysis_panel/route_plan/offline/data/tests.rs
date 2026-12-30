use super::*;
use prost::Message;

#[derive(Message)]
struct Block {
    #[prost(message, required, tag = "1")]
    strings: Strings,
    #[prost(message, repeated, tag = "2")]
    groups: Vec<Group>,
}

#[derive(Message)]
struct Strings {
    #[prost(bytes, repeated, tag = "1")]
    values: Vec<Vec<u8>>,
}

#[derive(Message)]
struct Group {
    #[prost(message, repeated, tag = "1")]
    nodes: Vec<PbfNode>,
    #[prost(message, repeated, tag = "3")]
    ways: Vec<PbfWay>,
    #[prost(message, repeated, tag = "4")]
    relations: Vec<Relation>,
}

#[derive(Message)]
struct PbfNode {
    #[prost(sint64, required, tag = "1")]
    id: i64,
    #[prost(sint64, required, tag = "8")]
    lat: i64,
    #[prost(sint64, required, tag = "9")]
    lon: i64,
}

#[derive(Message)]
struct PbfWay {
    #[prost(int64, required, tag = "1")]
    id: i64,
    #[prost(uint32, repeated, tag = "2")]
    keys: Vec<u32>,
    #[prost(uint32, repeated, tag = "3")]
    values: Vec<u32>,
    #[prost(sint64, repeated, tag = "8")]
    refs: Vec<i64>,
}

#[derive(Message)]
struct Relation {
    #[prost(int64, required, tag = "1")]
    id: i64,
    #[prost(uint32, repeated, tag = "2")]
    keys: Vec<u32>,
    #[prost(uint32, repeated, tag = "3")]
    values: Vec<u32>,
    #[prost(int32, repeated, tag = "8")]
    roles: Vec<i32>,
    #[prost(sint64, repeated, tag = "9")]
    refs: Vec<i64>,
    #[prost(int32, repeated, tag = "10")]
    kinds: Vec<i32>,
}

fn way(id: i64, from: i64, to: i64, denied: bool) -> PbfWay {
    PbfWay {
        id,
        keys: if denied { vec![1, 3, 5] } else { vec![1, 3] },
        values: if denied { vec![2, 4, 6] } else { vec![2, 4] },
        refs: vec![from, to - from],
    }
}

pub(in super::super::super) fn road_extract(offset: (f64, f64)) -> Vec<u8> {
    // A->B->C is a forbidden turn; A->B->D->C is legal. E is
    // reachable only by a private one-way road from C and is pruned.
    let strings = [
        "",
        "highway",
        "residential",
        "oneway",
        "yes",
        "access",
        "private",
        "type",
        "restriction",
        "no_straight_on",
        "from",
        "via",
        "to",
    ];
    let block = Block {
        strings: Strings {
            values: strings.into_iter().map(|s| s.as_bytes().into()).collect(),
        },
        groups: vec![
            Group {
                nodes: [
                    (1, 0, 0),
                    (2, 0, 50_000),
                    (3, 0, 100_000),
                    (4, 50_000, 75_000),
                    (5, 0, 150_000),
                ]
                .into_iter()
                .map(|(id, lat, lon)| PbfNode {
                    id,
                    lat: lat + (offset.0 * 1.0e7).round() as i64,
                    lon: lon + (offset.1 * 1.0e7).round() as i64,
                })
                .collect(),
                ..Default::default()
            },
            Group {
                ways: vec![
                    way(101, 1, 2, false),
                    way(102, 2, 3, false),
                    way(103, 2, 4, false),
                    way(104, 4, 3, false),
                    way(105, 3, 5, true),
                ],
                ..Default::default()
            },
            Group {
                relations: vec![Relation {
                    id: 201,
                    keys: vec![7, 8],
                    values: vec![8, 9],
                    roles: vec![10, 11, 12],
                    refs: vec![101, 2 - 101, 102 - 2],
                    kinds: vec![1, 0, 1],
                }],
                ..Default::default()
            },
        ],
    };
    pbf::fixture(&block.encode_to_vec())
}

#[test]
fn local_pbf_round_trip_obeys_oneway_access_and_turn_at_stop() {
    let root = tempfile::tempdir().unwrap();
    let extract = root.path().join("fixture.osm.pbf");
    fs::write(&extract, road_extract((0.0, 0.0))).unwrap();
    let cancel = CancellationToken::new();
    let meta = import(root.path(), &extract, &cancel, |_| {}).unwrap();
    assert_eq!(installed(root.path()).unwrap(), Some(meta.clone()));
    fs::remove_file(extract).unwrap();
    let (loaded, graph) = load(root.path(), &cancel).unwrap();
    assert_eq!(meta, loaded);
    assert!(!graph.0.contains_key(&5));
    let points = [(0.0, 0.0), (0.0, 0.005), (0.0, 0.01)];
    let route = super::super::route(root.path(), &points, &cancel).unwrap();
    let geometry: Vec<_> = route.routes_v1.as_ref().unwrap()[0].segments[0]
        .geometry()
        .collect();
    assert_eq!(geometry.len(), 4);
    assert!(geometry[2].0 > 0.004);
    assert!(
        super::super::route(root.path(), &[points[2], points[0]], &cancel)
            .unwrap_err()
            .contains("No drive")
    );
}

#[test]
fn failed_install_keeps_roads_and_truncation_is_detected() {
    let root = tempfile::tempdir().unwrap();
    let extract = root.path().join("fixture.osm.pbf");
    fs::write(&extract, road_extract((0.0, 0.0))).unwrap();
    let cancel = CancellationToken::new();
    let meta = import(root.path(), &extract, &cancel, |_| {}).unwrap();
    let cache = graph_path(root.path());
    let original = fs::read(&cache).unwrap();
    let mut newer = meta.clone();
    newer.name = "replacement".into();
    let (_, graph) = load(root.path(), &cancel).unwrap();
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert!(publish(root.path(), &newer, &graph, &stopped).is_err());
    fs::write(&extract, b"\0\0\0\x05").unwrap();
    assert!(import(root.path(), &extract, &cancel, |_| {}).is_err());
    assert_eq!(fs::read(&cache).unwrap(), original);
    for lost in [1, 24, 32] {
        fs::write(&cache, &original[..original.len() - lost]).unwrap();
        assert!(load(root.path(), &cancel).is_err());
    }
    let mut corrupt = original;
    let index = corrupt.len() - 40;
    corrupt[index] ^= 0xff;
    fs::write(cache, corrupt).unwrap();
    assert!(load(root.path(), &cancel).is_err());
}
