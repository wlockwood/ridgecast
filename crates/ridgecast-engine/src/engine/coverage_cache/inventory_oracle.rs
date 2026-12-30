use super::*;
/// Test oracle: the original per-node scan, kept verbatim so tests can check that the batch
/// inventory produces byte-identical fingerprints.
pub(super) fn fingerprint_files(
    terrain_root: &Path,
    landcover_root: &Path,
    config: &crate::engine::terrain::TerrainManagerConfig,
    bounds: RasterBounds,
    is_current: impl Fn() -> bool,
) -> Option<CoverageKey> {
    let mut terrain_files = Vec::new();
    for (directory, source) in crate::engine::terrain::inventory::coverage_sources() {
        let root = terrain_root.join(directory);
        for entry in fs::read_dir(&root).ok()? {
            if !is_current() {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            if let Some(tile_bounds) =
                crate::engine::terrain::inventory::bounds_from_cache_file_name(
                    source,
                    name.to_str()?,
                )
                && intersects(bounds, tile_bounds)
            {
                terrain_files.push(revision(&entry.path(), terrain_root)?);
            }
        }
    }
    let mut cover_files = Vec::new();
    for entry in fs::read_dir(landcover_root).ok()? {
        if !is_current() {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        if let Some(id) = name.to_str()?.strip_suffix(".tif")
            && let Some((lat, lon)) = crate::engine::landcover::LandCoverManager::parse_tile_id(id)
            && intersects(
                bounds,
                RasterBounds {
                    south: lat as f64,
                    north: lat as f64 + 1.0,
                    west: lon as f64,
                    east: lon as f64 + 1.0,
                },
            )
        {
            cover_files.push(revision(&entry.path(), landcover_root)?);
        }
    }
    terrain_files.sort_by(|a, b| a.name.cmp(&b.name));
    cover_files.sort_by(|a, b| a.name.cmp(&b.name));
    Some(stable_digest(&serde_json::json!({
        "terrain": terrain_files, "landcover": cover_files,
        "local_dem_sources": config.local_dem_sources, "local_dem_first": config.local_dem_first,
        "sources": [config.enable_3dep, config.enable_3dep_s3_mirror, config.enable_gedtm30, config.enable_glo30, config.enable_legacy_skadi_fallback],
        "resolution": config.three_dep_target_resolution_m.to_bits(),
        "offsets": [config.three_dep_vertical_offset_m.to_bits(), config.gedtm30_vertical_offset_m.to_bits(), config.glo30_vertical_offset_m.to_bits()],
        "ocean": config.assume_missing_glo30_tiles_are_ocean,
        "fallback": config.fallback_elevation_m.to_bits(),
    })))
}
