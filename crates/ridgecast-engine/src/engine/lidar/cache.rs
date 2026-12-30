//! Content-addressed caches for LiDAR-derived surfaces.
//!
//! ```text
//! lidar/catalog/    resolved EPT acquisition sets
//! lidar/surfaces/   prepared obstruction/ground/density/support planes
//! lidar/tiles/      raw provider point-cloud tiles and dataset documents
//! ```
//!
//! # What belongs in a key
//!
//! Everything that can change the ground the surface is cut from: geometry,
//! data provenance, material mapping, and every version number involved.
//!
//! # What must not
//!
//! Transmit power, receive sensitivity, system loss, and directional antenna
//! gain. Those are cheap Rust-side directed-budget arithmetic. Including them
//! would re-download LiDAR after a power edit that cannot change propagation.

use super::{
    GEOMETRY_ALGORITHM_VERSION, MATERIAL_MAP_VERSION, PairRequest, SurfaceError, SurfaceErrorCode,
    SurfaceResult,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// Encoded candidates remain bounded before native LAS/LAZ validation.
pub(crate) const MAX_TILE_BYTES: usize = 512 * 1024 * 1024;
/// Striped locks: a tile path hashes to one of 64 mutexes, bounding memory while still
/// serializing readers, writers and invalidators of the same tile.
/// Held only for one tile's file operation; never hold it across network or decode work.
fn tile_lock(path: &Path) -> std::sync::MutexGuard<'static, ()> {
    crate::engine::disk_cache::mutation_guard(path)
}

/// Encoded tile bytes plus a SHA-256 `identity`, so a later invalidation can delete exactly
/// the body that failed to decode. `cached` is true when read from disk rather than fetched.
pub(crate) struct TileCandidate {
    pub bytes: Vec<u8>,
    pub cached: bool,
    pub identity: [u8; 32],
}

impl TileCandidate {
    pub fn new(bytes: Vec<u8>, cached: bool) -> Self {
        use sha2::Digest;
        let identity = sha2::Sha256::digest(&bytes).into();
        Self {
            bytes,
            cached,
            identity,
        }
    }
}

/// Reads a cached tile. `Ok(None)` means absent, unopenable or empty (a miss);
/// `Err` means it exceeds `MAX_TILE_BYTES` or memory admission, or a read failed midway.
/// Blocking file I/O: call from a worker. Refreshes the entry's recency for cache eviction.
pub(crate) fn read_tile(base: &str, key: &str) -> SurfaceResult<Option<TileCandidate>> {
    use std::io::Read;
    let Some(path) = tile_path(base, key) else {
        return Ok(None);
    };
    let _guard = tile_lock(&path);
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound {
                crate::engine::disk_cache::note_file_removed(&path);
            }
            return Ok(None);
        }
    };
    let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if length > MAX_TILE_BYTES as u64 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "cached LiDAR node exceeds the encoded byte limit",
        ));
    }
    let mut bytes = Vec::new();
    super::surface::memory::reserve_encoded(&mut bytes, length as usize, MAX_TILE_BYTES)?;
    let mut chunk = [0; 64 * 1024];
    loop {
        let read = file.read(&mut chunk).map_err(|error| {
            SurfaceError::new(
                SurfaceErrorCode::PdalFailed,
                format!("could not read cached LiDAR node {key}: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read) > MAX_TILE_BYTES {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "cached LiDAR node exceeds the encoded byte limit",
            ));
        }
        super::surface::memory::reserve_encoded(&mut bytes, read, MAX_TILE_BYTES)?;
        bytes.extend_from_slice(&chunk[..read]);
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    crate::engine::disk_cache::touch(&path);
    Ok(Some(TileCandidate::new(bytes, true)))
}

/// Compare under the same bounded lock used by publishers, so a late decoder
/// cannot delete a newer worker's replacement. Never retain a second whole body.
/// Returns true only if the file still hashed to `identity` and was removed.
pub(crate) fn invalidate_tile(base: &str, key: &str, identity: [u8; 32]) -> bool {
    use sha2::Digest;
    use std::io::Read;
    let Some(path) = tile_path(base, key) else {
        return false;
    };
    let _guard = tile_lock(&path);
    let Ok(mut file) = std::fs::File::open(&path) else {
        return false;
    };
    let mut hash = sha2::Sha256::new();
    let mut chunk = [0; 64 * 1024];
    let mut total = 0usize;
    loop {
        let Ok(read) = file.read(&mut chunk) else {
            return false;
        };
        if read == 0 {
            break;
        }
        total = total.saturating_add(read);
        if total > MAX_TILE_BYTES {
            return false;
        }
        hash.update(&chunk[..read]);
    }
    if <[u8; 32]>::from(hash.finalize()) != identity {
        return false;
    }
    drop(file);
    if std::fs::remove_file(&path).is_ok() {
        crate::engine::disk_cache::note_file_removed(&path);
        true
    } else {
        false
    }
}

/// File publication is manifest-last for surfaces and replace-by-rename for
/// raw candidates. An old destination survives write, sync or rename failure.
pub(crate) fn write_bytes_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file_mut().sync_all()?;
    let _mutation = crate::engine::disk_cache::mutation_guard(path);
    temporary.persist(path).map_err(|e| e.error)?;
    crate::engine::disk_cache::note_file_written(path, bytes.len() as u64);
    Ok(())
}

/// Atomically writes a surface manifest. `check_cancel` runs once after the slow write and
/// sync but before the rename, so a canceled job never publishes.
pub(crate) fn publish_manifest(
    path: &Path,
    bytes: &[u8],
    check_cancel: &impl Fn() -> SurfaceResult<()>,
) -> SurfaceResult<()> {
    use std::io::Write;
    let write_error = |error: std::io::Error| {
        SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            error.to_string(),
        )
    };
    let parent = path.parent().ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            "manifest has no cache directory",
        )
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(write_error)?;
    temporary.write_all(bytes).map_err(write_error)?;
    temporary.as_file_mut().sync_all().map_err(write_error)?;
    // This is the commit boundary, after potentially slow writes/sync.
    check_cancel()?;
    let _mutation = crate::engine::disk_cache::mutation_guard(path);
    temporary.persist(path).map_err(|e| write_error(e.error))?;
    crate::engine::disk_cache::note_file_written(path, bytes.len() as u64);
    Ok(())
}

pub(crate) fn lease_tile(base: &str, key: &str) -> Option<crate::engine::disk_cache::CacheLease> {
    let path = tile_path(base, key)?;
    Some(crate::engine::disk_cache::CacheLease::acquire(path))
}

pub(crate) fn lease_tiles<'a>(
    base: &str,
    keys: impl IntoIterator<Item = &'a str>,
) -> Vec<crate::engine::disk_cache::CacheLease> {
    keys.into_iter()
        .filter_map(|key| lease_tile(base, key))
        .collect()
}

/// Single-flight for downloads: concurrent callers with the same key share one `fetch`.
/// The first caller (leader) runs it; the rest wait and receive a clone of its result.
#[derive(Default)]
pub(crate) struct AssetCoordinator {
    flights: std::sync::Mutex<std::collections::HashMap<String, Arc<FlightState>>>,
}

struct FlightState {
    lock: std::sync::Mutex<FlightStatus>,
    cvar: std::sync::Condvar,
}

enum FlightStatus {
    InProgress,
    Complete(SurfaceResult<CoordinatedAsset>),
}

#[derive(Clone, Debug)]
pub(crate) struct CoordinatedAsset {
    pub bytes: Vec<u8>,
    pub persisted: bool,
}

/// On drop without `completed` (the fetch panicked), wakes waiters with a canceled error and
/// clears the flight so a later caller can retry instead of waiting forever.
struct LeaderGuard<'a> {
    coordinator: &'a AssetCoordinator,
    key: &'a str,
    state: Arc<FlightState>,
    completed: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut guard = self.state.lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = FlightStatus::Complete(Err(SurfaceError::canceled()));
            self.state.cvar.notify_all();
            let mut flights = self
                .coordinator
                .flights
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            flights.remove(self.key);
        }
    }
}

pub(crate) static ASSET_COORDINATOR: std::sync::LazyLock<AssetCoordinator> =
    std::sync::LazyLock::new(AssetCoordinator::default);

impl AssetCoordinator {
    /// Runs `fetch` on this thread if no flight for `key` exists; otherwise blocks (polling
    /// `cancel` every 25 ms) for the leader's result. A canceled waiter returns `Canceled`
    /// without affecting the leader or other waiters. Blocking: worker threads only.
    pub(crate) fn coordinate<F>(
        &self,
        key: &str,
        cancel: &std::sync::atomic::AtomicBool,
        fetch: F,
    ) -> SurfaceResult<Vec<u8>>
    where
        F: FnOnce() -> SurfaceResult<Vec<u8>>,
    {
        self.coordinate_asset(key, cancel, || {
            fetch().map(|bytes| CoordinatedAsset {
                bytes,
                persisted: false,
            })
        })
        .map(|asset| asset.bytes)
    }

    pub(crate) fn coordinate_asset<F>(
        &self,
        key: &str,
        cancel: &std::sync::atomic::AtomicBool,
        fetch: F,
    ) -> SurfaceResult<CoordinatedAsset>
    where
        F: FnOnce() -> SurfaceResult<CoordinatedAsset>,
    {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let flight = {
            let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = flights.get(key) {
                existing.clone()
            } else {
                let state = Arc::new(FlightState {
                    lock: std::sync::Mutex::new(FlightStatus::InProgress),
                    cvar: std::sync::Condvar::new(),
                });
                flights.insert(key.to_string(), state.clone());
                drop(flights);

                let mut guard = LeaderGuard {
                    coordinator: self,
                    key,
                    state: state.clone(),
                    completed: false,
                };

                let result = fetch();
                guard.completed = true;

                {
                    let mut lock = state.lock.lock().unwrap_or_else(|e| e.into_inner());
                    *lock = FlightStatus::Complete(result.clone());
                    state.cvar.notify_all();
                }

                let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
                flights.remove(key);

                return result;
            }
        };

        let mut guard = flight.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                FlightStatus::Complete(result) => return result.clone(),
                FlightStatus::InProgress => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(SurfaceError::canceled());
                    }
                    let (new_guard, _) = flight
                        .cvar
                        .wait_timeout(guard, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = new_guard;
                    if cancel.load(Ordering::Relaxed) {
                        return Err(SurfaceError::canceled());
                    }
                }
            }
        }
    }
}

/// Returns whether the bytes were published; prefetch must not credit a failed save.
pub(crate) fn store_tile(base: &str, key: &str, bytes: &[u8]) -> bool {
    let Some(path) = tile_path(base, key) else {
        return false;
    };
    write_bytes_atomically(&path, bytes).is_ok()
}

/// Cache-entry format version. Bumping it makes every existing entry a miss
/// without needing to delete anything.
const ENTRY_FORMAT_VERSION: u32 = 1;

static ROOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

fn root_lock() -> &'static RwLock<Option<PathBuf>> {
    ROOT.get_or_init(|| RwLock::new(None))
}

/// Points the LiDAR caches at the active RidgeCast cache root.
#[cfg(any(test, feature = "test-support"))]
pub fn configure(cache_root: &Path) {
    let _ = prepare(cache_root);
    configure_prepared(cache_root);
}

/// Create every LiDAR store before a proposed cache root becomes active.
pub(crate) fn prepare(cache_root: &Path) -> std::io::Result<()> {
    let root = cache_root.join("lidar");
    for store in Store::ALL {
        let directory = root.join(store.directory());
        std::fs::create_dir_all(&directory).map_err(|error| {
            crate::save_diagnostics::contextual_error(
                &directory,
                crate::save_diagnostics::SaveOperation::PrepareDirectory,
                error,
            )
        })?;
    }
    Ok(())
}

/// Switch the active root after `prepare` has completed successfully.
pub(crate) fn configure_prepared(cache_root: &Path) {
    let root = cache_root.join("lidar");
    *root_lock()
        .write()
        .unwrap_or_else(|error| error.into_inner()) = Some(root);
}

/// The active `lidar` cache directory, or `None` before any root is configured (all path
/// helpers then return `None` and nothing is cached).
pub fn root() -> Option<PathBuf> {
    root_lock()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    Catalog,
    Surfaces,
    /// Raw EPT point-cloud tiles exactly as the provider served them.
    ///
    /// Surfaces are cropped per request, so a node blob, its neighbour's blob
    /// and the link corridor between them are three separate cache entries that
    /// nonetheless cover overlapping ground and are built from the very same
    /// provider tiles. Without this store each of those builds re-downloads
    /// them: a single neighbourhood produced 78 surfaces from one acquisition,
    /// 38% of them overlapping, and fetched the same few dozen tiles for every
    /// one.
    Tiles,
}

impl Store {
    pub const ALL: [Self; 3] = [Self::Catalog, Self::Surfaces, Self::Tiles];

    pub const fn directory(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Surfaces => "surfaces",
            Self::Tiles => "tiles",
        }
    }

    pub fn path(self) -> Option<PathBuf> {
        root().map(|root| root.join(self.directory()))
    }
}

/// On-disk location for one immutable provider document beside the tiles.
///
/// The dataset header and hierarchy pages are re-read for every crop, and a
/// published EPT dataset does not rewrite them. Keeping them next to the tiles
/// they describe means a rebuild walks the octree from disk instead of issuing
/// a request per page.
///
/// `name` reaches us from a downloaded manifest, so it is restricted to the
/// shapes the format actually uses and can never contain a separator.
pub fn dataset_document_path(base_url: &str, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(
        Store::Tiles
            .path()?
            .join(digest(base_url))
            .join("index")
            .join(format!("{name}.json")),
    )
}

/// On-disk location for one provider tile.
///
/// Datasets are separated by a digest of their base URL so two providers cannot
/// collide on a shared node key like `0-0-0-0`, and the tile key is sanitised
/// because it reaches us from a downloaded manifest.
pub fn tile_path(base_url: &str, tile_key: &str) -> Option<PathBuf> {
    if tile_key.is_empty()
        || !tile_key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return None;
    }
    Some(
        Store::Tiles
            .path()?
            .join(digest(base_url))
            .join(format!("{tile_key}.laz")),
    )
}

/// The cache root is process-global, so any test that repoints it must hold
/// this first. Shared across modules because more than one of them does.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub static TEST_ROOT_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Caller holds `TEST_ROOT_GUARD`; restore even an initially unconfigured root.
#[cfg(any(test, feature = "test-support"))]
pub struct TestRootRestore(Option<PathBuf>);

#[cfg(any(test, feature = "test-support"))]
impl TestRootRestore {
    /// Save without installing a new root when activation itself is under test.
    #[cfg(test)]
    pub(crate) fn capture() -> Self {
        Self(root())
    }

    pub fn replace(cache_root: &Path) -> Self {
        let restore = Self(root());
        configure(cache_root);
        restore
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestRootRestore {
    fn drop(&mut self) {
        *root_lock()
            .write()
            .unwrap_or_else(|error| error.into_inner()) = self.0.take();
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// A 128-bit FNV-1a digest of the canonical key text.
///
/// This addresses cache entries and detects truncation or corruption; it is not
/// a security boundary, and the cache is not a trust boundary either — entries
/// are produced by this process and validated on read.
fn digest(text: &str) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for byte in text.as_bytes() {
        hash ^= *byte as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

/// Formats a float so that two runs with the same value always produce the same
/// key text, and a value that differs below display precision cannot collide.
fn stable(value: f64) -> String {
    if value.is_finite() {
        format!("{:.6}", value)
    } else {
        "nan".to_string()
    }
}

/// One closed ring rendered so that tracing the same outline differently cannot
/// produce a different string.
///
/// A polygonised land-cover component has no inherent first vertex or winding
/// direction, and nothing downstream depends on either — the crop is the same
/// ground whichever corner the trace started from. Rotating to the smallest
/// vertex and taking the lexicographically smaller of the two directions
/// removes both degrees of freedom.
fn canonical_ring(ring: &[(f64, f64)]) -> String {
    // A closed ring repeats its first point; drop it so rotation is well
    // defined. Seven decimal places of degrees (about 1 cm) keep float noise out of the key.
    let closed = ring.len() >= 2 && ring.first() == ring.last();
    let points: Vec<String> = ring[..ring.len() - usize::from(closed)]
        .iter()
        .map(|(x, y)| format!("{x:.7}:{y:.7}"))
        .collect();
    if points.is_empty() {
        return String::new();
    }
    // A ring can visit its smallest vertex more than once, so every occurrence is a candidate
    // start in both directions; the lexicographically smallest sequence wins either way.
    let smallest = points.iter().min().expect("checked non-empty");
    let forward: Vec<&str> = points.iter().map(String::as_str).collect();
    let backward: Vec<&str> = forward.iter().rev().copied().collect();
    [forward, backward]
        .into_iter()
        .flat_map(|order| {
            (0..order.len())
                .filter(|&start| order[start] == smallest.as_str())
                .map(|start| {
                    let mut rotated = order.clone();
                    rotated.rotate_left(start);
                    rotated
                })
                .collect::<Vec<_>>()
        })
        .min()
        .expect("the smallest vertex occurs at least once")
        .join(";")
}

/// Key for a surface, derived from the ground it actually covers.
///
/// The former key hashed the request, which for a node blob includes the raw
/// land-cover footprint polygon. Two runs can outline the same component with
/// different vertices — a different starting point around the ring is enough —
/// and the prepared surface is a plain rectangle around that outline's envelope
/// either way. The request differed, so the key differed, so the identical
/// surface was built again: one node accumulated 22 byte-identical copies of
/// itself, each one a fresh crop.
///
/// Keying on the prepared rings instead means anything that produces the same
/// ground produces the same key.
///
/// The rings are geographic, deliberately. Two requests never share a local
/// frame — each is centered on its own terminals — so keying on frame
/// coordinates would give two names to one rectangle and defeat the snapping
/// that put them on the same grid in the first place. Rounded to about a
/// centimeter of latitude: far finer than any surface, coarse enough that float
/// noise cannot split an entry in two.
/// Returns the `"invalid-surface-request"` sentinel (never a valid digest) for unvalidated input.
pub fn surface_key(rings: &[Vec<(f64, f64)>], request: &PairRequest) -> String {
    if request.validate().is_err()
        || rings.len() > 4096
        || rings
            .iter()
            .any(|ring| ring.len() < 4 || ring.len() > 1_000_000)
        || rings
            .iter()
            .flatten()
            .any(|&(lon, lat)| !super::geometry::valid_coordinate(lat, lon))
    {
        return "invalid-surface-request".into();
    }
    let mut outlines: Vec<String> = rings.iter().map(|ring| canonical_ring(ring)).collect();
    outlines.sort();
    digest(&format!(
        "v{ENTRY_FORMAT_VERSION}|geom{GEOMETRY_ALGORITHM_VERSION}|mat{MATERIAL_MAP_VERSION}\
         |provider={}|res={}|rings={}",
        request.source_key(),
        stable(request.dsm_resolution_m),
        outlines.join("|"),
    ))
}

/// The selected set depends on required geometry as well as advisory context.
/// Unlike prepared surface keys, two requests inside the same crop rectangle
/// cannot share a catalog answer unless they ask for the same required ground.
/// Custom discovery roots additionally own their persistent selection cache.
pub fn catalog_key(request: &PairRequest) -> String {
    let root_url = super::sources::native_discovery_url(request.dsm_source);
    catalog_key_for_discovery_url(request, &root_url)
}

/// Captured-root form for discovery callers: the key and fetch must use the
/// same catalog URL even if the editable source catalog reloads in between.
/// Default roots retain the original selection keys byte-for-byte so existing
/// offline acquisition answers remain available after upgrading.
pub(crate) fn catalog_key_for_discovery_url(request: &PairRequest, root_url: &str) -> String {
    let legacy = legacy_catalog_key(request);
    if legacy == "invalid-catalog-request" {
        return legacy;
    }
    let default_root = match request.dsm_source {
        crate::engine::propagation::DsmSource::Usgs3dep => {
            "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson"
        }
        crate::engine::propagation::DsmSource::NoaaDigitalCoast => {
            "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/catalog.json"
        }
    };
    if root_url == default_root {
        legacy
    } else {
        digest(&format!("catalog-root1|selection={legacy}|root={root_url}"))
    }
}

fn legacy_catalog_key(request: &PairRequest) -> String {
    // Compatibility key API: public acquisition rejects the request first.
    // Invalid inputs never reach frame construction or canonical ring allocation.
    if request.validate().is_err() {
        return "invalid-catalog-request".into();
    }
    // Even footprint-only requests use the terminal-derived metric frame for
    // required interior probes and the snapped advisory context. Moving that
    // frame can move probes across survey holes without changing the footprint.
    let frame = super::geometry::LocalFrame::for_pair(request);
    let context_m = if request.clutter_footprints.is_empty() {
        0.0
    } else {
        request.surface_context_m
    };
    let mut footprints: Vec<_> = request
        .clutter_footprints
        .iter()
        .map(|ring| canonical_ring(ring))
        .collect();
    footprints.sort();
    footprints.dedup();
    let corridor = if request.surface_footprints_only {
        String::new()
    } else {
        format!(
            "a={}:{}|b={}:{}|half={}|spans={:?}",
            request.a.lat,
            request.a.lon,
            request.b.lat,
            request.b.lon,
            request.corridor_half_width_m,
            super::catalog::requested_spans(request)
        )
    };
    digest(&format!(
        "catalog3|geom{GEOMETRY_ALGORITHM_VERSION}|provider={}|footprints_only={}|frame={}:{}:{}|{corridor}|context={context_m}|footprints={}",
        request.source_key(),
        request.surface_footprints_only,
        frame.origin_lat,
        frame.origin_lon,
        frame.bearing_rad,
        footprints.join("|"),
    ))
}

// ---------------------------------------------------------------------------
// Entries
// ---------------------------------------------------------------------------

fn entry_path(store: Store, key: &str) -> Option<PathBuf> {
    store.path().map(|path| path.join(format!("{key}.json")))
}

/// Completeness describes catalog discovery, not geographic coverage. A fully
/// queried provider may legitimately cover only part of the requested ground.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub acquisitions: Vec<super::catalog::Acquisition>,
    #[serde(default)]
    pub complete: bool,
}

/// Loads a cached catalog answer. Legacy entries (a bare acquisition list) load as
/// `complete: false`. `None` on a miss, unreadable file, or the invalid-request sentinel key.
pub fn load_catalog(key: &str) -> Option<CatalogEntry> {
    if key == "invalid-catalog-request" {
        return None;
    }
    let path = entry_path(Store::Catalog, key)?;
    let bytes = std::fs::read(&path).ok()?;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredCatalog {
        Current(CatalogEntry),
        Legacy(Vec<super::catalog::Acquisition>),
    }
    let entry = match serde_json::from_slice(&bytes).ok()? {
        StoredCatalog::Current(entry) => entry,
        StoredCatalog::Legacy(acquisitions) => CatalogEntry {
            acquisitions,
            complete: false,
        },
    };
    crate::engine::disk_cache::touch(&path);
    Some(entry)
}

/// Best-effort write; failures are ignored (the answer is simply re-resolved next time).
pub fn store_catalog(key: &str, entry: &CatalogEntry) {
    if key == "invalid-catalog-request" {
        return;
    }
    if let Some(path) = entry_path(Store::Catalog, key) {
        let _ = write_atomic(&path, entry);
    }
}

pub const UNCOVERED_SURFACE_FORMAT_VERSION: u32 = 1;
pub const UNCOVERED_SURFACE_TTL_SECS: u64 = 7 * 24 * 3600;

/// Persisted confirmation that a node footprint/catalog query returned
/// `NoAcquisitionCoverage` under the current catalog configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UncoveredSurfaceRecord {
    pub format: u32,
    pub surface_key: String,
    pub bounds: [f64; 4],
    pub recorded_unix_secs: u64,
}

pub fn uncovered_surface_file_key(surface_key: &str, catalog_key: &str) -> String {
    format!(
        "uncovered-{}",
        digest(&format!("uncovered1|{surface_key}|{catalog_key}"))
    )
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn remove_uncovered_file(path: &Path) {
    let _mutation = crate::engine::disk_cache::mutation_guard(path);
    if std::fs::remove_file(path).is_ok() {
        crate::engine::disk_cache::note_file_removed(path);
    }
}

/// Loads a persisted negative confirmation if present, valid, and within TTL.
/// Corrupt or expired files are removed best-effort.
pub fn load_uncovered_surface(file_key: &str) -> Option<UncoveredSurfaceRecord> {
    if !file_key.starts_with("uncovered-") {
        return None;
    }
    let path = entry_path(Store::Catalog, file_key)?;
    let Ok(bytes) = std::fs::read(&path) else {
        return None;
    };
    let record: Option<UncoveredSurfaceRecord> = serde_json::from_slice(&bytes).ok();
    let valid = record.as_ref().is_some_and(|record| {
        record.format == UNCOVERED_SURFACE_FORMAT_VERSION
            && record.bounds.iter().all(|v| v.is_finite())
            && now_unix_secs().saturating_sub(record.recorded_unix_secs)
                <= UNCOVERED_SURFACE_TTL_SECS
    });
    if !valid {
        remove_uncovered_file(&path);
        return None;
    }
    crate::engine::disk_cache::touch(&path);
    record
}

/// Best-effort write for a confirmed uncovered LiDAR record.
pub fn store_uncovered_surface(file_key: &str, record: &UncoveredSurfaceRecord) {
    if !file_key.starts_with("uncovered-") {
        return;
    }
    if let Some(path) = entry_path(Store::Catalog, file_key) {
        let _ = write_atomic(&path, record);
    }
}

/// Removes persisted uncovered records matching `predicate` (and any unreadable/corrupt
/// uncovered records encountered during the scan).
pub fn remove_uncovered_surfaces_matching(
    mut predicate: impl FnMut(&UncoveredSurfaceRecord) -> bool,
) {
    let _ = visit_uncovered_matches(&mut predicate, &|| true, |path| {
        remove_uncovered_file(&path)
    });
}

fn uncovered_matches(
    path: &Path,
    predicate: &mut impl FnMut(&UncoveredSurfaceRecord) -> bool,
) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UncoveredSurfaceRecord>(&bytes).ok())
        .is_none_or(|record| {
            record.format != UNCOVERED_SURFACE_FORMAT_VERSION || predicate(&record)
        })
}

/// Stage only matching markers. Recheck each before removal in case it changed
/// while the rest of the catalog was being scanned.
pub(crate) fn plan_uncovered_removals(
    mut predicate: impl FnMut(&UncoveredSurfaceRecord) -> bool,
    current: &impl Fn() -> bool,
) -> Option<impl FnOnce()> {
    let mut paths = Vec::new();
    visit_uncovered_matches(&mut predicate, current, |path| paths.push(path))?;
    Some(move || {
        for path in paths {
            if !current() {
                break;
            }
            if uncovered_matches(&path, &mut predicate) {
                remove_uncovered_file(&path);
            }
        }
    })
}

fn visit_uncovered_matches(
    predicate: &mut impl FnMut(&UncoveredSurfaceRecord) -> bool,
    current: &impl Fn() -> bool,
    mut visit: impl FnMut(PathBuf),
) -> Option<()> {
    current().then_some(())?;
    let Some(dir) = Store::Catalog.path() else {
        return Some(());
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Some(());
    };
    for entry in entries {
        current().then_some(())?;
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("uncovered-")
            || name.starts_with("uncovered-cat-")
            || !name.ends_with(".json")
        {
            continue;
        }
        let path = entry.path();
        if uncovered_matches(&path, predicate) {
            visit(path);
        }
    }
    current().then_some(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct UncoveredCatalogRecord {
    format: u32,
    recorded_unix_secs: u64,
}

fn uncovered_catalog_file_key(catalog_key: &str) -> String {
    format!(
        "uncovered-cat-{}",
        digest(&format!("uncovered-cat1|{catalog_key}"))
    )
}

/// True when a complete provider catalog query for `catalog_key` previously confirmed no usable
/// acquisitions within TTL. Expired or corrupt records are removed best-effort.
pub fn is_uncovered_catalog(catalog_key: &str) -> bool {
    if catalog_key == "invalid-catalog-request" {
        return false;
    }
    let file_key = uncovered_catalog_file_key(catalog_key);
    let Some(path) = entry_path(Store::Catalog, &file_key) else {
        return false;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let record: Option<UncoveredCatalogRecord> = serde_json::from_slice(&bytes).ok();
    let valid = record.as_ref().is_some_and(|record| {
        record.format == UNCOVERED_SURFACE_FORMAT_VERSION
            && now_unix_secs().saturating_sub(record.recorded_unix_secs)
                <= UNCOVERED_SURFACE_TTL_SECS
    });
    if !valid {
        remove_uncovered_file(&path);
        return false;
    }
    crate::engine::disk_cache::touch(&path);
    true
}

/// Best-effort persistence for a complete empty provider catalog query.
pub fn store_uncovered_catalog(catalog_key: &str) {
    if catalog_key == "invalid-catalog-request" {
        return;
    }
    let file_key = uncovered_catalog_file_key(catalog_key);
    if let Some(path) = entry_path(Store::Catalog, &file_key) {
        let _ = write_atomic(
            &path,
            &UncoveredCatalogRecord {
                format: UNCOVERED_SURFACE_FORMAT_VERSION,
                recorded_unix_secs: now_unix_secs(),
            },
        );
    }
}

/// Removes a persisted uncovered-catalog entry for `catalog_key`.
pub fn remove_uncovered_catalog(catalog_key: &str) {
    if catalog_key == "invalid-catalog-request" {
        return;
    }
    let file_key = uncovered_catalog_file_key(catalog_key);
    if let Some(path) = entry_path(Store::Catalog, &file_key)
        && path.exists()
    {
        remove_uncovered_file(&path);
    }
}

/// Clears all persisted uncovered LiDAR records from `Store::Catalog`.
pub fn clear_uncovered_surfaces() {
    let Some(dir) = Store::Catalog.path() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("uncovered-") && name.ends_with(".json") {
            remove_uncovered_file(&entry.path());
        }
    }
}

/// Writes through a temporary file and renames it into place, so a crash or a
/// full disk leaves either the old entry or the new one, never a mixture.
fn write_atomic<T: Serialize>(path: &Path, value: &T) -> SurfaceResult<()> {
    let bytes = serde_json::to_vec(value).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            error.to_string(),
        )
    })?;
    write_bytes_atomically(path, &bytes).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("could not write a cache entry: {error}"),
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_that_revisits_its_smallest_vertex_has_one_key() {
        // A bow-tie style trace through (0,0) twice, started from each visit and run both ways.
        let a = (0.0, 0.0);
        let ring = [a, (1.0, 0.0), (1.0, 1.0), a, (0.0, 2.0), (0.5, 2.0)];
        let rotated = [a, (0.0, 2.0), (0.5, 2.0), a, (1.0, 0.0), (1.0, 1.0)];
        let mut reversed = ring;
        reversed.reverse();
        let key = canonical_ring(&ring);
        assert_eq!(canonical_ring(&rotated), key);
        assert_eq!(canonical_ring(&reversed), key);
    }

    /// The cache root is process-global, so tests that repoint it must not run
    /// alongside one another.
    use super::TEST_ROOT_GUARD as ROOT_GUARD;

    /// Points the stores at a private directory so tile-path tests do not
    /// depend on, or disturb, the real cache. Hold the returned guard for as
    /// long as the paths are being asserted on.
    fn isolated_root(name: &str) -> std::sync::MutexGuard<'static, ()> {
        let guard = ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        configure(&scratch_dir(name));
        guard
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ridgecast-tiles-{}-{name}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn tiles_from_different_datasets_never_share_a_path() {
        let _root = isolated_root("datasets");
        let a = tile_path("https://example.test/one/", "3-1-2-0").expect("valid key");
        let b = tile_path("https://example.test/two/", "3-1-2-0").expect("valid key");
        assert_ne!(a, b, "two providers collided on a shared node key");
        assert_eq!(a.file_name(), b.file_name());
        assert_ne!(a.parent(), b.parent());
    }

    #[test]
    fn the_same_tile_always_resolves_to_the_same_path() {
        let _root = isolated_root("stable");
        assert_eq!(
            tile_path("https://example.test/one/", "10-511-300-7"),
            tile_path("https://example.test/one/", "10-511-300-7"),
        );
    }

    #[test]
    fn dataset_documents_sit_beside_the_tiles_they_describe() {
        let _root = isolated_root("documents");
        let header = dataset_document_path("https://example.test/one/", "ept").expect("valid");
        let page = dataset_document_path("https://example.test/one/", "0-0-0-0").expect("valid");
        let tile = tile_path("https://example.test/one/", "0-0-0-0").expect("valid");
        assert_ne!(header, page);
        // Same dataset, so they share its directory but not its tile namespace:
        // a page and a tile with the same key must not overwrite one another.
        assert_ne!(page, tile);
        assert_eq!(header.parent(), page.parent());
        assert_eq!(page.parent().and_then(|p| p.parent()), tile.parent());
    }

    #[test]
    fn a_document_name_can_never_escape_its_store() {
        let _root = isolated_root("doc-escape");
        for hostile in ["../ept", "..", "a/b", "", "ept.json", &"x".repeat(65)] {
            assert!(
                dataset_document_path("https://example.test/one/", hostile).is_none(),
                "{hostile:?} was accepted as a document name"
            );
        }
        assert!(dataset_document_path("https://example.test/one/", "ept").is_some());
        assert!(dataset_document_path("https://example.test/one/", "6-10-16-32").is_some());
    }

    #[test]
    fn a_tile_key_can_never_escape_its_store() {
        let _root = isolated_root("escape");
        // Keys arrive inside a downloaded manifest, so they are untrusted.
        for hostile in [
            "../../etc/passwd",
            "..",
            "3-1-2-0/../../x",
            "3-1-2-0.laz",
            r"C:\windows",
            "",
        ] {
            assert!(
                tile_path("https://example.test/one/", hostile).is_none(),
                "{hostile:?} was accepted as a tile key"
            );
        }
        assert!(tile_path("https://example.test/one/", "0-0-0-0").is_some());
    }
    use crate::engine::lidar::Terminal;
    use crate::engine::propagation::DsmSource;

    fn request() -> PairRequest {
        PairRequest {
            label: "A <-> B".into(),
            corridor_spans: vec![(0.0, 1.0)],
            a: Terminal {
                node_id: "a".into(),
                name: "A".into(),
                lat: 47.0,
                lon: -122.0,
                height_agl_m: 30.0,
            },
            b: Terminal {
                node_id: "b".into(),
                name: "B".into(),
                lat: 47.05,
                lon: -122.05,
                height_agl_m: 20.0,
            },
            distance_m: 6_500.0,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: None,
            catalog_revision: None,
            corridor_half_width_m: 100.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 1.0,
            surface_footprints_only: false,
            clutter_footprints: Vec::new(),
        }
    }

    /// Keys are derived from the prepared rings, so the tests build them the
    /// same way the caller does.
    fn key_of(request: &PairRequest) -> String {
        let frame = super::super::geometry::LocalFrame::for_pair(request);
        let rings: Vec<Vec<_>> = super::super::geometry::surface_rings(request, &frame)
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&(x, y)| {
                        let (lat, lon) = frame.inverse(x, y);
                        (lon, lat)
                    })
                    .collect()
            })
            .collect();
        surface_key(&rings, request)
    }

    #[test]
    fn canonical_requested_geometry_reuses_a_catalog_entry() {
        let _root = isolated_root("catalog-canonical");
        let mut first = request();
        first.corridor_spans = vec![(0.0, 0.4), (0.3, 0.6), (0.6, 1.0)];
        first.clutter_footprints = vec![vec![
            (-122.0, 47.0),
            (-121.9, 47.0),
            (-121.9, 47.1),
            (-122.0, 47.0),
        ]];
        let mut equivalent = first.clone();
        equivalent.corridor_spans = vec![(0.0, 1.0)];
        equivalent.clutter_footprints = vec![vec![
            (-121.9, 47.1),
            (-121.9, 47.0),
            (-122.0, 47.0),
            (-121.9, 47.1),
        ]];
        store_catalog(
            &catalog_key(&first),
            &CatalogEntry {
                acquisitions: Vec::new(),
                complete: true,
            },
        );
        assert!(load_catalog(&catalog_key(&equivalent)).is_some());
        equivalent.dsm_source = DsmSource::NoaaDigitalCoast;
        assert!(load_catalog(&catalog_key(&equivalent)).is_none());
    }

    #[test]
    fn widened_footprint_cannot_load_the_old_western_catalog_selection() {
        let _root = isolated_root("catalog-footprint");
        let mut west = request();
        west.surface_footprints_only = true;
        west.clutter_footprints = vec![vec![
            (-122.01, 46.99),
            (-122.0, 46.99),
            (-122.0, 47.01),
            (-122.01, 47.01),
            (-122.01, 46.99),
        ]];
        store_catalog(
            &catalog_key(&west),
            &CatalogEntry {
                acquisitions: Vec::new(),
                complete: true,
            },
        );
        assert!(load_catalog(&catalog_key(&west)).is_some());
        let mut eastward = west.clone();
        for (lon, _) in &mut eastward.clutter_footprints[0] {
            if *lon == -122.0 {
                *lon = -121.95;
            }
        }
        assert!(load_catalog(&catalog_key(&eastward)).is_none());
    }

    #[test]
    fn catalog_identity_separates_requested_spans_and_geometry_mode() {
        let baseline = request();
        let mut short = baseline.clone();
        short.corridor_spans = vec![(0.1, 0.11)];
        assert_ne!(catalog_key(&baseline), catalog_key(&short));
        let mut footprint = baseline.clone();
        footprint.surface_footprints_only = true;
        assert_ne!(catalog_key(&baseline), catalog_key(&footprint));
        let mut moved = baseline.clone();
        moved.a.lat += 0.00001;
        assert_ne!(catalog_key(&baseline), catalog_key(&moved));
    }

    #[test]
    fn default_discovery_roots_preserve_existing_catalog_keys() {
        let mut request = request();
        for (provider, root) in [
            (
                DsmSource::Usgs3dep,
                "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson",
            ),
            (
                DsmSource::NoaaDigitalCoast,
                "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/entwine/stac/catalog.json",
            ),
        ] {
            request.dsm_source = provider;
            assert_eq!(
                catalog_key_for_discovery_url(&request, root),
                legacy_catalog_key(&request)
            );
            let alternate =
                catalog_key_for_discovery_url(&request, "https://example.test/catalog-a.json");
            assert_ne!(alternate, legacy_catalog_key(&request));
            assert_ne!(
                alternate,
                catalog_key_for_discovery_url(&request, "https://example.test/catalog-b.json")
            );
            assert_eq!(
                catalog_key_for_discovery_url(&request, root),
                legacy_catalog_key(&request)
            );
        }
        request.a.lat = f64::NAN;
        assert_eq!(
            catalog_key_for_discovery_url(&request, "https://example.test/catalog.json"),
            "invalid-catalog-request"
        );
    }

    #[test]
    fn custom_discovery_cannot_reuse_complete_persistent_default_selection() {
        let _root = isolated_root("catalog-root-identity");
        let request = request();
        let default_key = legacy_catalog_key(&request);
        let first_custom =
            catalog_key_for_discovery_url(&request, "https://example.test/catalog-a.json");
        let second_custom =
            catalog_key_for_discovery_url(&request, "https://example.test/catalog-b.json");
        store_catalog(
            &default_key,
            &CatalogEntry {
                acquisitions: Vec::new(),
                complete: true,
            },
        );
        assert!(load_catalog(&default_key).unwrap().complete);
        assert!(load_catalog(&first_custom).is_none());
        store_catalog(
            &first_custom,
            &CatalogEntry {
                acquisitions: Vec::new(),
                complete: true,
            },
        );
        assert!(load_catalog(&first_custom).unwrap().complete);
        assert!(load_catalog(&second_custom).is_none());
        assert!(load_catalog(&default_key).unwrap().complete);
    }

    /// Anything that changes the ground the surface is cut from has to change
    /// the key. A stale crop silently answers with the wrong terrain.
    #[test]
    fn every_geometry_input_changes_the_surface_key() {
        let baseline = request();
        let base_key = key_of(&baseline);

        let mut moved = baseline.clone();
        moved.a.lat += 0.0001;
        assert_ne!(key_of(&moved), base_key, "terminal position");

        let mut wider = baseline.clone();
        wider.corridor_half_width_m = 200.0;
        assert_ne!(key_of(&wider), base_key, "corridor width");

        let mut contextual = baseline.clone();
        contextual.clutter_footprints = vec![vec![
            (-122.001, 46.999),
            (-121.990, 46.999),
            (-121.990, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
        ]];
        contextual.surface_context_m = 100.0;
        assert_ne!(key_of(&contextual), base_key, "surface context margin");
        assert_ne!(
            catalog_key(&contextual),
            catalog_key(&baseline),
            "catalog selection must also follow the context margin"
        );

        let mut finer = baseline.clone();
        finer.dsm_resolution_m = 0.5;
        assert_ne!(key_of(&finer), base_key, "DSM resolution");

        let mut other_provider = baseline.clone();
        other_provider.dsm_source = DsmSource::NoaaDigitalCoast;
        assert_ne!(key_of(&other_provider), base_key, "provider");
    }

    #[test]
    fn two_requests_cutting_the_same_ground_share_one_entry() {
        // The defect this key exists to fix: a node blob outlines its
        // land-cover component, and two runs can trace the same component from
        // different starting vertices. The prepared surface is a rectangle
        // around that outline either way, so it must resolve to one entry —
        // one node had accumulated 22 byte-identical copies of itself.
        let mut first = request();
        first.corridor_half_width_m = 1.0;
        first.clutter_footprints = vec![vec![
            (-122.001, 46.999),
            (-121.990, 46.999),
            (-121.990, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
        ]];
        // Same ring, walked from a different corner.
        let mut second = first.clone();
        second.clutter_footprints = vec![vec![
            (-121.990, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
            (-121.990, 46.999),
            (-121.990, 47.010),
        ]];

        assert_eq!(
            key_of(&first),
            key_of(&second),
            "the same ground produced two cache entries"
        );
    }

    #[test]
    fn genuinely_different_ground_still_separates() {
        let mut first = request();
        first.corridor_half_width_m = 1.0;
        first.clutter_footprints = vec![vec![
            (-122.001, 46.999),
            (-121.990, 46.999),
            (-121.990, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
        ]];
        let mut larger = first.clone();
        larger.clutter_footprints = vec![vec![
            (-122.001, 46.999),
            (-121.980, 46.999),
            (-121.980, 47.010),
            (-122.001, 47.010),
            (-122.001, 46.999),
        ]];
        assert_ne!(key_of(&first), key_of(&larger));
    }

    #[test]
    fn radio_settings_are_absent_from_the_key() {
        // The request type deliberately has no RF parameters: the prepared
        // surface is ground data, independent of the radio using it.
        let baseline = request();
        assert_eq!(key_of(&baseline), key_of(&baseline));
    }
}
#[test]
fn stale_corruption_invalidation_preserves_a_newer_payload() {
    let _guard = TEST_ROOT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:1/compare-invalidation/";
    store_tile(base, "0-0-0-0", b"old corrupt bytes");
    let candidate = read_tile(base, "0-0-0-0").unwrap().unwrap();
    std::thread::spawn(move || store_tile(base, "0-0-0-0", b"new complete candidate"))
        .join()
        .unwrap();
    assert!(!invalidate_tile(base, "0-0-0-0", candidate.identity));
    let replacement = read_tile(base, "0-0-0-0").unwrap().unwrap();
    assert_eq!(replacement.bytes, b"new complete candidate");
    assert!(invalidate_tile(base, "0-0-0-0", replacement.identity));
    assert!(read_tile(base, "0-0-0-0").unwrap().is_none());
}

#[test]
fn atomic_replacement_failure_preserves_old_bytes() {
    let _guard = TEST_ROOT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("test_manifest.json");
    std::fs::write(&file, b"original content").unwrap();

    // Publication with canceled callback must fail without destroying original file
    let canceled = || Err(SurfaceError::canceled());
    let result = publish_manifest(&file, b"replacement content", &canceled);
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"original content",
        "publication failure must preserve old bytes"
    );
}

#[test]
fn concurrent_misses_fetch_once_and_waiters_cancel_independently() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    let fetch_count = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicBool::new(false));

    let f_count = fetch_count.clone();
    let f_started = started.clone();
    let cancel_leader = Arc::new(AtomicBool::new(false));

    // Leader thread: takes 100ms
    let leader = std::thread::spawn(move || {
        ASSET_COORDINATOR.coordinate("shared-asset-key", &cancel_leader, || {
            f_started.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(100));
            f_count.fetch_add(1, Ordering::Relaxed);
            Ok(vec![1, 2, 3, 4])
        })
    });

    // Wait until leader starts
    while !started.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(2));
    }

    // Waiter 1: will be canceled mid-flight
    let cancel_waiter1 = Arc::new(AtomicBool::new(false));
    let c1 = cancel_waiter1.clone();
    let waiter1 = std::thread::spawn(move || {
        ASSET_COORDINATOR.coordinate("shared-asset-key", &c1, || {
            panic!("waiter should not invoke fetch!");
        })
    });

    // Waiter 2: waits until completion
    let cancel_waiter2 = Arc::new(AtomicBool::new(false));
    let c2 = cancel_waiter2.clone();
    let waiter2 = std::thread::spawn(move || {
        ASSET_COORDINATOR.coordinate("shared-asset-key", &c2, || {
            panic!("waiter should not invoke fetch!");
        })
    });

    // Cancel waiter 1 immediately
    cancel_waiter1.store(true, Ordering::Release);
    let r1 = waiter1.join().unwrap();
    assert!(r1.is_err());
    assert_eq!(r1.unwrap_err().code, SurfaceErrorCode::Canceled);

    // Leader and waiter 2 succeed!
    let r_leader = leader.join().unwrap();
    let r2 = waiter2.join().unwrap();
    assert_eq!(r_leader.unwrap(), vec![1, 2, 3, 4]);
    assert_eq!(r2.unwrap(), vec![1, 2, 3, 4]);

    // Fetch was executed exactly once!
    assert_eq!(fetch_count.load(Ordering::Relaxed), 1);
}

#[test]
fn single_flight_preserves_unpublished_status_for_waiters() {
    let coordinator = Arc::new(AssetCoordinator::default());
    let (started, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let leader_coordinator = coordinator.clone();
    let leader = std::thread::spawn(move || {
        leader_coordinator.coordinate_asset(
            "publication",
            &std::sync::atomic::AtomicBool::new(false),
            || {
                started.send(()).unwrap();
                released.recv().unwrap();
                Ok(CoordinatedAsset {
                    bytes: vec![1, 2, 3],
                    persisted: false,
                })
            },
        )
    });
    ready
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let waiter_coordinator = coordinator.clone();
    let waiter = std::thread::spawn(move || {
        waiter_coordinator.coordinate_asset(
            "publication",
            &std::sync::atomic::AtomicBool::new(false),
            || panic!("waiter must share the leader"),
        )
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if coordinator
            .flights
            .lock()
            .unwrap()
            .get("publication")
            .is_some_and(|state| Arc::strong_count(state) >= 4)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "waiter did not join the flight"
        );
        std::thread::yield_now();
    }
    release.send(()).unwrap();
    assert!(!leader.join().unwrap().unwrap().persisted);
    let shared = waiter.join().unwrap().unwrap();
    assert_eq!(shared.bytes, [1, 2, 3]);
    assert!(!shared.persisted);
}

#[test]
fn uncovered_surface_records_persist_validate_ttl_and_clear() {
    let _guard = TEST_ROOT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = TestRootRestore::replace(scratch.path());

    let key_a = uncovered_surface_file_key("surf-a", "cat-1");
    let key_b = uncovered_surface_file_key("surf-b", "cat-1");
    assert!(key_a.starts_with("uncovered-"));
    assert_ne!(key_a, key_b);

    let now = now_unix_secs();
    let rec_a = UncoveredSurfaceRecord {
        format: UNCOVERED_SURFACE_FORMAT_VERSION,
        surface_key: "surf-a".into(),
        bounds: [-123.0, 46.0, -122.9, 46.1],
        recorded_unix_secs: now,
    };
    let rec_b = UncoveredSurfaceRecord {
        format: UNCOVERED_SURFACE_FORMAT_VERSION,
        surface_key: "surf-b".into(),
        bounds: [-122.0, 45.0, -121.9, 45.1],
        recorded_unix_secs: now,
    };
    store_uncovered_surface(&key_a, &rec_a);
    store_uncovered_surface(&key_b, &rec_b);
    assert_eq!(load_uncovered_surface(&key_a), Some(rec_a.clone()));
    assert_eq!(load_uncovered_surface(&key_b), Some(rec_b));

    remove_uncovered_surfaces_matching(|rec| rec.surface_key == "surf-a");
    assert!(load_uncovered_surface(&key_a).is_none());
    assert!(load_uncovered_surface(&key_b).is_some());

    // Expired record is deleted on load.
    let expired_key = uncovered_surface_file_key("surf-expired", "cat-1");
    store_uncovered_surface(
        &expired_key,
        &UncoveredSurfaceRecord {
            format: UNCOVERED_SURFACE_FORMAT_VERSION,
            surface_key: "surf-expired".into(),
            bounds: [0.0, 0.0, 1.0, 1.0],
            recorded_unix_secs: now.saturating_sub(UNCOVERED_SURFACE_TTL_SECS + 10),
        },
    );
    let expired_path = entry_path(Store::Catalog, &expired_key).unwrap();
    assert!(expired_path.is_file());
    assert!(load_uncovered_surface(&expired_key).is_none());
    assert!(!expired_path.exists());

    // Corrupt JSON is deleted on load.
    let corrupt_key = uncovered_surface_file_key("surf-corrupt", "cat-1");
    let corrupt_path = entry_path(Store::Catalog, &corrupt_key).unwrap();
    std::fs::write(&corrupt_path, b"{not valid json").unwrap();
    assert!(load_uncovered_surface(&corrupt_key).is_none());
    assert!(!corrupt_path.exists());

    clear_uncovered_surfaces();
    assert!(load_uncovered_surface(&key_b).is_none());

    // Persisted empty-catalog records round-trip and clear with remove/clear helpers.
    let cat_key = "cat-empty-1";
    assert!(!is_uncovered_catalog(cat_key));
    store_uncovered_catalog(cat_key);
    assert!(is_uncovered_catalog(cat_key));
    remove_uncovered_catalog(cat_key);
    assert!(!is_uncovered_catalog(cat_key));
    store_uncovered_catalog(cat_key);
    clear_uncovered_surfaces();
    assert!(!is_uncovered_catalog(cat_key));
}
