use super::{MEMORY_LIMIT, bounds_rectangles, decode, source, tile_cache_path};
use crate::engine::disk_cache::{self, CacheCategory};
use crate::engine::download_tracker;
use crate::engine::terrain::RasterBounds;
use crate::export_job::ExportControl;
use crate::offline_task::{DataReadiness, Status, tile_row};
use std::path::Path;

const LIMIT: usize = 256;
const NAME: &str = "site_water_classification";

/// Worker-only. Use the source namespace and native detail actually consumed by the
/// scan. A decoded empty tile is positive evidence of land.
pub(crate) fn inspect(
    root: &Path,
    bounds: RasterBounds,
    prepare: bool,
    control: &ExportControl,
) -> Result<DataReadiness, String> {
    let unavailable = |status, note: &str| tile_row(NAME, 0, 0, Some(status), note.to_owned());
    if bounds.south < -85.05112878
        || bounds.north > 85.05112878
        || bounds.west < -180.
        || bounds.east > 180.
    {
        return Ok(unavailable(
            Status::Unsupported,
            "The search footprint extends outside the supported vector tile area.",
        ));
    }
    let generation = download_tracker::current_download_generation();
    let revision = disk_cache::clear_revision(CacheCategory::MapTiles);
    let canceled = || {
        control.canceled()
            || disk_cache::clear_revision(CacheCategory::MapTiles) != revision
            || (prepare
                && (!download_tracker::is_cancel_generation_current(generation)
                    || download_tracker::control_state()
                        != download_tracker::DownloadControlState::Running))
    };
    let checkpoint = || {
        if canceled() {
            Err("Water tile task interrupted. Check download controls and retry.".to_owned())
        } else {
            Ok(())
        }
    };
    checkpoint()?;
    let _trigger = download_tracker::set_download_trigger(
        download_tracker::DownloadTrigger::OfflineWaterPreparation,
    );
    let metadata = root.join("metadata.json");
    let client = prepare.then(source::client).transpose()?;
    let source = match source::load_metadata(&metadata)
        .or_else(|_| source::load_metadata(&root.join("previous.json")))
    {
        Ok(source) => source,
        Err(_) => {
            let Some(client) = &client else {
                return Ok(unavailable(
                    Status::Missing,
                    "No readable OpenFreeMap source metadata is cached. Prepare online to identify the required detail tiles.",
                ));
            };
            let fetched = source::fetch_metadata(client, generation, &canceled)
                .map_err(|error| error.to_string())
                .and_then(|source| {
                    checkpoint()?;
                    source::save_metadata(&metadata, &source)?;
                    Ok(source)
                });
            checkpoint()?;
            match fetched {
                Ok(source) => source,
                Err(error) => {
                    let mut row =
                        unavailable(Status::Missing, "OpenFreeMap metadata is unavailable.");
                    row.preparation_issue = Some(error);
                    return Ok(row);
                }
            }
        }
    };
    let Some(parts) = bounds_rectangles(bounds, source.max_zoom, LIMIT) else {
        return Ok(unavailable(
            Status::Capped,
            "The full Site Finder footprint exceeds the 256 detail-tile task limit. Narrow the search area.",
        ));
    };
    let mut valid = 0;
    let mut bytes = 0usize;
    let mut memory_cap = false;
    let mut preparation_issue = None;
    for (tile, _) in &parts {
        checkpoint()?;
        let path = tile_cache_path(root, &source, *tile);
        let decode = |raw: &[u8]| decode::decode(&source::decompress(raw, &canceled)?, &canceled);
        let cached = source::read_tile(&path, &canceled).and_then(|raw| decode(&raw));
        let geometry = cached.ok().or_else(|| {
            let client = client.as_ref()?;
            let result = source::fetch_tile(client, &source, *tile, generation, &canceled)
                .map_err(|error| error.to_string())
                .and_then(|(raw, geometry)| {
                    source::write_tile(&path, &raw, &canceled).map_err(|e| e.to_string())?;
                    Ok(geometry)
                });
            match result {
                Ok(geometry) => Some(geometry),
                Err(error) => {
                    preparation_issue.get_or_insert(error);
                    None
                }
            }
        });
        if let Some(geometry) = geometry {
            if bytes.saturating_add(geometry.bytes) > MEMORY_LIMIT {
                memory_cap = true;
            } else {
                bytes += geometry.bytes;
                valid += 1;
            }
        }
    }
    checkpoint()?;
    let note = if memory_cap {
        "The detailed water geometry exceeds the scan snapshot memory budget. Narrow the search area.".into()
    } else {
        format!(
            "OpenFreeMap detail zoom {} across the search and edge-cell footprints. Missing or corrupt tiles leave Site Finder using available land-cover evidence.",
            source.max_zoom
        )
    };
    let mut row = tile_row(
        NAME,
        valid,
        parts.len(),
        memory_cap.then_some(Status::Capped),
        note,
    );
    row.preparation_issue = preparation_issue;
    Ok(row)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::slippy::TileId;
    use crate::water_vector::{test_utils, tile_bounds};

    #[test]
    fn source_detail_tiles_require_integrity_and_decodable_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let id = TileId {
            x: 31,
            y: 30,
            zoom: 6,
        };
        let b = tile_bounds(id);
        // Strictly inside one tile; the next east tile remains missing.
        let center = RasterBounds {
            west: b.west + 0.1,
            east: b.east - 0.1,
            south: b.south + 0.1,
            north: b.north - 0.1,
        };
        let check = |bounds| inspect(dir.path(), bounds, false, &Default::default()).unwrap();
        let missing = check(center);
        assert_eq!(missing.status, Status::Missing);
        assert_eq!(missing.requested_probes, 0);
        let _runtime = test_utils::test_runtime(dir.path().to_owned(), 6);
        let source = source::load_metadata(&dir.path().join("metadata.json")).unwrap();
        let path = tile_cache_path(dir.path(), &source, id);
        assert_eq!(check(center).requested_probes, 1);
        source::write_tile(&path, b"invalid MVT", &|| false).unwrap();
        assert_eq!(check(center).status, Status::Missing);
        source::write_tile(&path, test_utils::EMPTY_WATER, &|| false).unwrap();
        assert_eq!(check(center).status, Status::Ready);
        assert_eq!(
            check(RasterBounds {
                east: b.east + 0.2,
                ..center
            })
            .status,
            Status::Partial
        );
        assert_eq!(
            check(RasterBounds {
                west: -179.,
                east: 179.,
                north: 84.,
                south: -84.
            })
            .status,
            Status::Capped
        );
        std::fs::write(path, []).unwrap();
        assert_eq!(check(center).status, Status::Missing);
    }
}
