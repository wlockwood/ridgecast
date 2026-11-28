use super::*;
use std::cell::OnceCell;
/// Memory cap for one inventory. Past it, capture gives up and callers fall back to scanning
/// per node, so a huge cache directory cannot exhaust memory.
const INVENTORY_BYTES: usize = 8 * 1024 * 1024;
/// One cached tile file: its path relative to the root, the area it covers, and its stat
/// result, taken lazily so only files that some node actually needs are stat'ed.
struct Entry {
    name: String,
    bounds: RasterBounds,
    revision: OnceCell<Option<FileRevision>>,
}
/// Worker-local, one-checkpoint inventory. Later read/solve checkpoints still
/// perform fresh scans, including external filesystem changes.
struct Inventory {
    terrain: Vec<Entry>,
    cover: Vec<Entry>,
    name_bytes: usize,
    limit: usize,
}
impl Inventory {
    /// Adds an entry, checking the byte limit against the capacity the vectors would reach
    /// (not just their length) before growing. `None` means the limit or an allocation failed.
    fn push(&mut self, terrain: bool, name: String, bounds: RasterBounds) -> Option<()> {
        let other_capacity = if terrain {
            self.cover.capacity()
        } else {
            self.terrain.capacity()
        };
        let entries = if terrain {
            &mut self.terrain
        } else {
            &mut self.cover
        };
        let names = self
            .name_bytes
            .checked_add(name.capacity().checked_mul(2)?)?;
        if entries.len() == entries.capacity() {
            let next = (entries.capacity().max(16)).checked_mul(2)?;
            if (next.checked_add(other_capacity)?)
                .checked_mul(std::mem::size_of::<Entry>())?
                .checked_add(names)?
                > self.limit
            {
                return None;
            }
            entries.try_reserve_exact(next - entries.len()).ok()?;
        }
        let retained = (entries.capacity().checked_add(other_capacity)?)
            .checked_mul(std::mem::size_of::<Entry>())?
            .checked_add(names)?;
        if retained > self.limit {
            return None;
        }
        self.name_bytes = names;
        entries.push(Entry {
            name,
            bounds,
            revision: OnceCell::new(),
        });
        Some(())
    }
    /// Lists every terrain and land-cover cache file once. `None` on cancellation, an
    /// unreadable directory, or the size limit.
    fn capture(
        terrain_root: &Path,
        cover_root: &Path,
        is_current: &impl Fn() -> bool,
    ) -> Option<Self> {
        Self::capture_with_limit(terrain_root, cover_root, is_current, INVENTORY_BYTES)
    }
    fn capture_with_limit(
        terrain_root: &Path,
        cover_root: &Path,
        is_current: &impl Fn() -> bool,
        limit: usize,
    ) -> Option<Self> {
        if !is_current() {
            return None;
        }
        let mut inventory = Self {
            terrain: Vec::new(),
            cover: Vec::new(),
            name_bytes: 0,
            limit,
        };
        for (directory, source) in crate::engine::terrain::inventory::coverage_sources() {
            for entry in inventory_read_dir(&terrain_root.join(directory)).ok()? {
                if !is_current() {
                    return None;
                }
                let entry = entry.ok()?;
                let name = entry.file_name();
                let name = name.to_str()?;
                if let Some(bounds) =
                    crate::engine::terrain::inventory::bounds_from_cache_file_name(source, name)
                {
                    inventory.push(true, format!("{directory}/{name}"), bounds)?;
                }
            }
        }
        for entry in inventory_read_dir(cover_root).ok()? {
            if !is_current() {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_str()?;
            if let Some(id) = name.strip_suffix(".tif")
                && let Some((lat, lon)) =
                    crate::engine::landcover::LandCoverManager::parse_tile_id(id)
            {
                inventory.push(
                    false,
                    name.to_owned(),
                    RasterBounds {
                        south: lat as f64,
                        north: lat as f64 + 1.0,
                        west: lon as f64,
                        east: lon as f64 + 1.0,
                    },
                )?;
            }
        }
        Some(inventory)
    }
    /// Stat results, sorted by name, for entries overlapping `bounds`; each file is stat'ed at
    /// most once per inventory. `None` on cancellation or a file that cannot be stat'ed.
    fn revisions(
        entries: &[Entry],
        root: &Path,
        bounds: RasterBounds,
        is_current: &impl Fn() -> bool,
    ) -> Option<Vec<FileRevision>> {
        let mut files = Vec::new();
        for entry in entries {
            if !is_current() {
                return None;
            }
            if intersects(bounds, entry.bounds) {
                files.push(
                    entry
                        .revision
                        .get_or_init(|| revision(&root.join(&entry.name), root))
                        .as_ref()?
                        .clone(),
                );
            }
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Some(files)
    }
    fn fingerprint(
        &self,
        terrain_root: &Path,
        cover_root: &Path,
        config: &crate::engine::terrain::TerrainManagerConfig,
        bounds: RasterBounds,
        is_current: &impl Fn() -> bool,
    ) -> Option<CoverageKey> {
        let terrain_files = Self::revisions(&self.terrain, terrain_root, bounds, is_current)?;
        let cover_files = Self::revisions(&self.cover, cover_root, bounds, is_current)?;
        Some(super::fingerprint_digest(
            config,
            terrain_files,
            cover_files,
        ))
    }
}
/// Fingerprints many nodes from one directory walk instead of one walk per node. Results are
/// identical to `fingerprint_files` per node; if the inventory cannot be built it falls back
/// to that per-node scan.
pub(super) fn fingerprint_batch_files(
    terrain_root: &Path,
    cover_root: &Path,
    config: &crate::engine::terrain::TerrainManagerConfig,
    bounds: &[RasterBounds],
    is_current: impl Fn() -> bool,
) -> Vec<Option<CoverageKey>> {
    let inventory = Inventory::capture(terrain_root, cover_root, &is_current);
    fingerprint_with_inventory(
        inventory,
        terrain_root,
        cover_root,
        config,
        bounds,
        &is_current,
    )
}
fn fingerprint_with_inventory(
    inventory: Option<Inventory>,
    terrain_root: &Path,
    cover_root: &Path,
    config: &crate::engine::terrain::TerrainManagerConfig,
    bounds: &[RasterBounds],
    is_current: &impl Fn() -> bool,
) -> Vec<Option<CoverageKey>> {
    bounds
        .iter()
        .map(|&bounds| match &inventory {
            Some(inventory) => {
                inventory.fingerprint(terrain_root, cover_root, config, bounds, is_current)
            }
            None => {
                if !is_current() {
                    None
                } else {
                    fingerprint_files(terrain_root, cover_root, config, bounds, is_current)
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::inventory_tests::{bounds, fixture};
    use super::*;
    #[test]
    fn batch_inventory_cached_metadata_is_advisory_fresh_validation_detects_edits() {
        let (root, terrain, cover) = fixture("fresh");
        let tile = terrain.join("3dep13/USGS_13_n48w123.tif");
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        fs::write(&tile, b"old").unwrap();
        let inventory = Inventory::capture(&terrain, &cover, &|| true).unwrap();
        let old = inventory
            .fingerprint(&terrain, &cover, &config, bounds(), &|| true)
            .unwrap();
        fs::write(&tile, b"equal-name replacement larger").unwrap();
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, bounds(), &|| true),
            Some(old)
        );
        assert_ne!(
            fingerprint_files(&terrain, &cover, &config, bounds(), || true),
            Some(old)
        );
        fs::remove_file(&tile).unwrap();
        assert_ne!(
            fingerprint_files(&terrain, &cover, &config, bounds(), || true),
            Some(old)
        );
        fs::write(
            terrain.join("3dep13/USGS_13_n48w123.tif"),
            b"higher priority published",
        )
        .unwrap();
        assert_ne!(
            fingerprint_files(&terrain, &cover, &config, bounds(), || true),
            Some(old)
        );
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn batch_inventory_metadata_failure_is_local_to_intersecting_nodes() {
        let (root, terrain, cover) = fixture("failure");
        let tile = terrain.join("3dep13/USGS_13_n48w123.tif");
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        fs::write(&tile, b"old").unwrap();
        let inventory = Inventory::capture(&terrain, &cover, &|| true).unwrap();
        fs::remove_file(&tile).unwrap();
        let away = RasterBounds {
            west: 10.0,
            east: 11.0,
            south: 10.0,
            north: 11.0,
        };
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, bounds(), &|| true),
            None
        );
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, away, &|| true),
            fingerprint_files(&terrain, &cover, &config, away, || true)
        );
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn batch_inventory_capacity_refusal_retains_original_fallback() {
        let (root, terrain, cover) = fixture("bound");
        fs::write(terrain.join("3dep13/USGS_13_n48w123.tif"), b"old").unwrap();
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        let refused = Inventory::capture_with_limit(&terrain, &cover, &|| true, 0);
        assert!(refused.is_none());
        assert_eq!(
            fingerprint_with_inventory(refused, &terrain, &cover, &config, &[bounds(); 3], &|| {
                true
            }),
            vec![fingerprint_files(&terrain, &cover, &config, bounds(), || true); 3]
        );
        let expected = fingerprint_files(&terrain, &cover, &config, bounds(), || true);
        // The same fallback used after capacity/allocation refusal remains the
        // fresh complete original scan, with no skipped files or forced cache miss.
        assert!(expected.is_some());
        let inventory = Inventory::capture(&terrain, &cover, &|| true).unwrap();
        let bytes = (inventory.terrain.capacity() + inventory.cover.capacity())
            * std::mem::size_of::<Entry>()
            + inventory.name_bytes;
        assert!(bytes <= INVENTORY_BYTES);
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, bounds(), &|| true),
            expected
        );
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn batch_inventory_cancellation_stops_capture_and_queries() {
        let (root, terrain, cover) = fixture("cancel");
        fs::write(terrain.join("3dep13/USGS_13_n48w123.tif"), b"old").unwrap();
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        assert!(Inventory::capture(&terrain, &cover, &|| false).is_none());
        let inventory = Inventory::capture(&terrain, &cover, &|| true).unwrap();
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, bounds(), &|| false),
            None
        );
        assert_eq!(
            fingerprint_batch_files(&terrain, &cover, &config, &[bounds(); 3], || false),
            vec![None; 3]
        );
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn batch_inventory_higher_priority_publication_during_capture_is_revalidated() {
        let (root, terrain, cover) = fixture("during-capture");
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        let legacy = crate::engine::terrain::inventory::coverage_sources()[3].0;
        fs::write(terrain.join(legacy).join("N47W123.hgt"), b"fallback tile").unwrap();
        let old = fingerprint_files(&terrain, &cover, &config, bounds(), || true).unwrap();
        let calls = std::cell::Cell::new(0usize);
        let inventory = Inventory::capture(&terrain, &cover, &|| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                fs::write(
                    terrain.join("3dep13/USGS_13_n48w123.tif"),
                    b"new higher-priority source",
                )
                .unwrap();
            }
            true
        })
        .unwrap();
        assert_eq!(
            inventory.fingerprint(&terrain, &cover, &config, bounds(), &|| true),
            Some(old),
            "already-enumerated higher-priority directory is an advisory snapshot"
        );
        assert_ne!(
            fingerprint_files(&terrain, &cover, &config, bounds(), || true),
            Some(old),
            "fresh validation sees actual new3DEP source replacing HGT fallback"
        );
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn batch_inventory_actual_cache_read_and_write_reject_source_changes() {
        let (root, terrain, cover) = fixture("read-write-boundaries");
        let config = crate::engine::terrain::TerrainManagerConfig::default();
        let legacy = crate::engine::terrain::inventory::coverage_sources()[3].0;
        fs::write(terrain.join(legacy).join("N47W123.hgt"), b"fallback tile").unwrap();
        let key =
            fingerprint_batch_files(&terrain, &cover, &config, &[bounds()], || true)[0].unwrap();
        let cache = CoverageCache::new(&root);
        cache.write_cache(key, &[1.25, -0.0, f32::NEG_INFINITY]);
        assert_eq!(
            cache
                .read_cache_if_current(key, || fingerprint_files(
                    &terrain,
                    &cover,
                    &config,
                    bounds(),
                    || true
                ) == Some(key))
                .unwrap()[0],
            1.25
        );
        let higher = terrain.join("3dep13/USGS_13_n48w123.tif");
        // The actual read completes, then an external publication occurs
        // before the production fresh-input validator accepts its payload.
        assert!(
            cache
                .read_cache_if_current(key, || {
                    fs::write(&higher, b"new higher priority").unwrap();
                    fingerprint_files(&terrain, &cover, &config, bounds(), || true) == Some(key)
                })
                .is_none()
        );
        let before_read = fingerprint_files(&terrain, &cover, &config, bounds(), || true).unwrap();
        assert_ne!(before_read, key);
        assert!(
            cache.read_cache(before_read).is_none(),
            "new pre-read key cannot consume old preflight values"
        );
        fs::remove_file(&higher).unwrap();
        let checks = std::cell::Cell::new(0usize);
        cache.write_cache_if_current(key, &[9.0], || {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                fs::write(&higher, b"published before solve commit").unwrap();
            }
            fingerprint_files(&terrain, &cover, &config, bounds(), || true) == Some(key)
        });
        assert_eq!(checks.get(), 2);
        assert_eq!(
            cache.read_cache(key).unwrap()[0],
            1.25,
            "late source change preserves original entry; stale solved values are not published"
        );
        let _ = fs::remove_dir_all(root);
    }
}
