//! Per-path mutation locks and land-cover crop revision tracking.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

static MUTATION_LOCKS: LazyLock<[Mutex<()>; 64]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(())));

// Automatic categorical crops need per-file invalidation without filesystem
// access on the map thread. Range-cache files are deliberately excluded.
static LAND_COVER_CROP_REVISIONS: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static LAND_COVER_CROP_GENERATION: AtomicU64 = AtomicU64::new(0);
static LAND_COVER_CROP_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn note_land_cover_crop_changed(path: &Path) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    if !(name.starts_with("worldcover_")
        || name.starts_with("canada2020_")
        || name.starts_with("modis2021_"))
        || !name.ends_with(".tif")
    {
        return;
    }
    let mut revisions = LAND_COVER_CROP_REVISIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if revisions.len() >= 65_536 && !revisions.contains_key(path) {
        revisions.clear();
        LAND_COVER_CROP_EPOCH.fetch_add(1, Ordering::Release);
    }
    let revision = revisions.entry(path.to_path_buf()).or_default();
    *revision = revision.wrapping_add(1).max(1);
    LAND_COVER_CROP_GENERATION.fetch_add(1, Ordering::Release);
}

pub fn land_cover_crop_generation() -> u64 {
    LAND_COVER_CROP_GENERATION.load(Ordering::Acquire)
}

pub(crate) fn land_cover_crop_epoch() -> u64 {
    LAND_COVER_CROP_EPOCH.load(Ordering::Acquire)
}

pub(crate) fn land_cover_crop_revision(path: &Path) -> u64 {
    LAND_COVER_CROP_REVISIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied()
        .unwrap_or(0)
}

/// Serialize final publication/removal together with inventory updates. Never
/// hold this across network, capacity admission or decoding.
pub(crate) fn mutation_guard(path: &Path) -> std::sync::MutexGuard<'static, ()> {
    mutation_lock(path)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(super) fn mutation_lock(path: &Path) -> &'static Mutex<()> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hash);
    &MUTATION_LOCKS[hash.finish() as usize % MUTATION_LOCKS.len()]
}
