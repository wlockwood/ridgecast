use super::*;

/// Builds a service with fixture metadata and the given tiles already decoded in memory. It
/// spawns no workers, so nothing fetches. The metadata files live in a temp dir that is removed
/// when this returns; only the in-memory state is expected to be used afterwards.
pub fn test_service(max_zoom: u8, tiles: &[(TileId, Vec<u8>)]) -> WaterVectorService {
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), max_zoom);
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime)),
    };
    for (tile, bytes) in tiles {
        test_set_tile(&service, *tile, bytes);
    }
    service
}

pub fn test_set_tile(service: &WaterVectorService, tile: TileId, bytes: &[u8]) {
    let geometry = Arc::new(decode::decode(bytes, &|| false).unwrap());
    let runtime = &service.owner.0;
    let mut state = runtime.state.lock().unwrap();
    let source = state.source.clone().unwrap();
    assert_eq!(source_tile(tile, &source), Some(tile));
    state.insert(
        Key {
            namespace: source.namespace.clone(),
            tile,
        },
        geometry,
    );
    publish_revision(runtime);
}

pub(super) fn test_runtime(root: PathBuf, max_zoom: u8) -> Arc<Runtime> {
    // Exercise the same stored-metadata validation used after a restart,
    // including the fixed HTTPS provider whitelist and namespace derivation.
    std::fs::create_dir_all(&root).unwrap();
    let metadata = serde_json::json!({
        "format": source::FORMAT,
        "fetched": source::epoch(),
        "tilejson": {
            "tilejson": "3.0.0",
            "tiles": ["https://tiles.openfreemap.org/planet/fixture/{z}/{x}/{y}.pbf"],
            "minzoom": 6,
            "maxzoom": max_zoom,
            "scheme": "xyz",
            "attribution": "OpenMapTiles © OpenStreetMap contributors"
        }
    });
    std::fs::write(
        root.join("metadata.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let source = Arc::new(source::load_metadata(&root.join("metadata.json")).unwrap());
    Arc::new(Runtime {
        root,
        state: Mutex::new(State {
            source: Some(source),
            previous: None,
            memory: HashMap::new(),
            materialized: HashSet::new(),
            bytes: 0,
            clock: 0,
            visible: HashSet::new(),
            area: Vec::new(),
            area_bounds: None,
            desired: HashSet::new(),
            queue: VecDeque::new(),
            active: HashSet::new(),
            failures: HashMap::new(),
            generation: download_tracker::cancel_all_generation(),
            control: download_tracker::control_state(),
            blocked: false,
            metadata_retry: Instant::now(),
            metadata_attempts: 0,
            metadata_active: false,
            loaded: true,
            cancellations: CancellationDiagnostics::default(),
        }),
        changed: Condvar::new(),
        revision: AtomicU64::new(0),
        stopped: AtomicBool::new(false),
        cache_generation: AtomicU64::new(disk_cache::clear_revision(CacheCategory::MapTiles)),
        wake: crate::jobs::Wake::default(),
    })
}

// A hand-encoded MVT 2 water layer with extent 4096 and no features.
#[cfg(test)]
pub(super) const EMPTY_WATER: &[u8] = &[
    0x1a, 0x0c, 0x0a, 0x05, b'w', b'a', b't', b'e', b'r', 0x28, 0x80, 0x20, 0x78, 0x02,
];

/// Encodes a one-polygon `water` MVT (extent 4096) for the given rectangle in tile units.
#[cfg(test)]
pub(super) fn rectangle_water(left: i32, top: i32, right: i32, bottom: i32) -> Vec<u8> {
    fn integer(mut value: u32, output: &mut Vec<u8>) {
        while value >= 128 {
            output.push((value as u8 & 127) | 128);
            value >>= 7;
        }
        output.push(value as u8);
    }
    fn field(number: u8, bytes: &[u8], output: &mut Vec<u8>) {
        output.push(number << 3 | 2);
        integer(bytes.len() as u32, output);
        output.extend_from_slice(bytes);
    }
    let mut geometry = Vec::new();
    let mut cursor = [0, 0];
    for (index, point) in [[left, top], [right, top], [right, bottom], [left, bottom]]
        .into_iter()
        .enumerate()
    {
        if index == 0 {
            integer(9, &mut geometry);
        } else if index == 1 {
            integer(26, &mut geometry);
        }
        for axis in 0..2 {
            let delta = point[axis] - cursor[axis];
            integer(((delta << 1) ^ (delta >> 31)) as u32, &mut geometry);
            cursor[axis] = point[axis];
        }
    }
    integer(15, &mut geometry);
    let mut feature = vec![0x18, 0x03];
    field(4, &geometry, &mut feature);
    let mut layer = Vec::new();
    field(1, b"water", &mut layer);
    field(2, &feature, &mut layer);
    layer.extend_from_slice(&[0x28, 0x80, 0x20, 0x78, 0x02]);
    let mut tile = Vec::new();
    field(3, &layer, &mut tile);
    tile
}
