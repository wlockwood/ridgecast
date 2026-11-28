//! A named geographic selection and disk-backed readiness report for offline work.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::engine::landcover::LandCoverManager;
use crate::engine::terrain::{RasterBounds, TerrainManager};

/// Whether a tracked download is progress toward the selected area: a user-requested area
/// download, not failed, whose tile overlaps (edges included) the selection.
fn is_active_area_download(
    trigger: &crate::engine::download_tracker::DownloadTrigger,
    status: crate::engine::download_tracker::DownloadStatus,
    tile: RasterBounds,
    selected: RasterBounds,
) -> bool {
    *trigger == crate::engine::download_tracker::DownloadTrigger::UserRequestedArea
        && status != crate::engine::download_tracker::DownloadStatus::Failed
        && tile.west <= selected.east
        && tile.east >= selected.west
        && tile.south <= selected.north
        && tile.north >= selected.south
}

/// Uncached-tile counts for the selected area. A `*_capped` flag means the area is too large for
/// one pass (the count stopped at the manager's tile cap), so the count is only a lower bound.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OfflineAvailability {
    pub(crate) terrain_missing: usize,
    pub(crate) terrain_capped: bool,
    pub(crate) land_cover_missing: usize,
    pub(crate) land_cover_capped: bool,
    pub(crate) terrain_applicable: bool,
    pub(crate) land_cover_applicable: bool,
    pub(crate) checked_at: Instant,
}

impl OfflineAvailability {
    /// True only when nothing is missing and neither count was capped.
    pub(crate) fn ready(self) -> bool {
        self.terrain_applicable
            && self.land_cover_applicable
            && self.terrain_missing == 0
            && !self.terrain_capped
            && self.land_cover_missing == 0
            && !self.land_cover_capped
    }

    pub(crate) fn capped(self) -> bool {
        self.terrain_capped || self.land_cover_capped
    }

    pub(crate) fn has_missing_tiles(self) -> bool {
        self.terrain_missing > 0 || self.land_cover_missing > 0
    }
}

struct CacheStamp {
    terrain: std::path::PathBuf,
    land_cover: std::path::PathBuf,
    terrain_config: u64,
    clears: [u64; 2],
    contents: [u64; 2],
}

impl CacheStamp {
    fn clears() -> [u64; 2] {
        use crate::engine::disk_cache::{CacheCategory, clear_revision};
        [
            clear_revision(CacheCategory::Terrain),
            clear_revision(CacheCategory::LandCover),
        ]
    }

    fn capture(terrain: &TerrainManager, land_cover: &LandCoverManager) -> Self {
        Self {
            terrain: terrain.cache_dir().to_path_buf(),
            land_cover: land_cover.cache_dir().to_path_buf(),
            terrain_config: terrain.configuration_revision(),
            clears: Self::clears(),
            contents: crate::engine::disk_cache::offline_tile_revisions(),
        }
    }

    fn is_current(&self, terrain: &TerrainManager, land_cover: &LandCoverManager) -> bool {
        self.terrain == terrain.cache_dir()
            && self.land_cover == land_cover.cache_dir()
            && self.terrain_config == terrain.configuration_revision()
            && self.clears == Self::clears()
    }

    fn contents_current(&self) -> bool {
        self.contents == crate::engine::disk_cache::offline_tile_revisions()
    }
}

/// The coordinate selection and its latest worker-side cache inspection.
/// Tile counting can visit many files, so only the receiver is touched by UI code.
pub(crate) struct OfflineArea {
    pub(crate) open: bool,
    pub(crate) west: f64,
    pub(crate) south: f64,
    pub(crate) east: f64,
    pub(crate) north: f64,
    pub(crate) report: Option<OfflineAvailability>,
    pub(crate) preparing: bool,
    pub(crate) cancelled: bool,
    /// Download-tracker cancel generation the current preparation started under.
    pub(crate) download_generation: Option<u64>,
    pub(crate) error: Option<String>,
    check_rx: Option<mpsc::Receiver<(u64, CacheStamp, OfflineAvailability)>>,
    report_stamp: Option<CacheStamp>,
    /// Bumped whenever the selection changes; a check result tagged with an older value is stale.
    generation: u64,
    last_check: Option<Instant>,
    /// When the missing-tile count last dropped; `poll` uses it to detect stalled preparation.
    pub(crate) last_progress: Option<Instant>,
}

impl Default for OfflineArea {
    fn default() -> Self {
        Self {
            open: false,
            west: 0.0,
            south: 0.0,
            east: 0.0,
            north: 0.0,
            report: None,
            preparing: false,
            cancelled: false,
            download_generation: None,
            error: None,
            check_rx: None,
            report_stamp: None,
            generation: 0,
            last_check: None,
            last_progress: None,
        }
    }
}

impl OfflineArea {
    /// The selection as bounds, or `None` unless all four values are finite, in range, and
    /// ordered (west < east, south < north). The box cannot cross the antimeridian.
    pub(crate) fn bounds(&self) -> Option<RasterBounds> {
        if ![self.west, self.south, self.east, self.north]
            .into_iter()
            .all(f64::is_finite)
            || !(-180.0..=180.0).contains(&self.west)
            || !(-180.0..=180.0).contains(&self.east)
            || !(-90.0..=90.0).contains(&self.south)
            || !(-90.0..=90.0).contains(&self.north)
            || self.west >= self.east
            || self.south >= self.north
        {
            return None;
        }
        Some(RasterBounds {
            west: self.west,
            south: self.south,
            east: self.east,
            north: self.north,
        })
    }

    /// Replaces the selection and discards the old report, error, and any in-flight check result.
    pub(crate) fn select(&mut self, bounds: RasterBounds) {
        self.generation = self.generation.wrapping_add(1);
        self.west = bounds.west;
        self.south = bounds.south;
        self.east = bounds.east;
        self.north = bounds.north;
        self.report = None;
        self.report_stamp = None;
        self.cancelled = false;
        self.error = None;
    }

    /// Call after the coordinates are edited in place: invalidates the report as `select` does.
    pub(crate) fn changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.report = None;
        self.report_stamp = None;
        self.cancelled = false;
        self.error = None;
    }

    pub(crate) fn checking(&self) -> bool {
        self.check_rx.is_some()
    }

    /// Starts a background cache inspection (counting files can be slow, so never on the UI
    /// thread). Does nothing if one is already running; sets `error` for invalid coordinates.
    /// The result arrives through `poll`, and `wake` prompts a repaint when it is ready.
    pub(crate) fn check(
        &mut self,
        terrain: Arc<TerrainManager>,
        land_cover: Arc<LandCoverManager>,
        wake: crate::jobs::Wake,
    ) {
        let Some(bounds) = self.bounds() else {
            self.error = Some("Enter valid west < east and south < north coordinates.".into());
            return;
        };
        if self.check_rx.is_some() {
            return;
        }
        self.error = None;
        self.last_check = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        self.check_rx = Some(rx);
        let generation = self.generation;
        let stamp = CacheStamp::capture(&terrain, &land_cover);
        std::thread::spawn(move || {
            let (terrain_missing, terrain_capped, terrain_applicable) =
                terrain.inspect_area_tiles(bounds);
            let (land_cover_missing, land_cover_capped, land_cover_applicable) =
                land_cover.inspect_nlcd_area(bounds);
            let _ = tx.send((
                generation,
                stamp,
                OfflineAvailability {
                    terrain_missing,
                    terrain_capped,
                    land_cover_missing,
                    land_cover_capped,
                    terrain_applicable,
                    land_cover_applicable,
                    checked_at: Instant::now(),
                },
            ));
            wake.notify();
        });
    }

    /// Per-frame, non-blocking update: ends preparation that was cancelled or has stalled
    /// (no progress for 30 s and no matching active download), and applies a finished check.
    /// Results from before the latest selection change are dropped.
    pub(crate) fn poll(&mut self, terrain: &TerrainManager, land_cover: &LandCoverManager) {
        if self.report_stamp.as_ref().is_some_and(|stamp| {
            !stamp.is_current(terrain, land_cover) || (!self.preparing && !stamp.contents_current())
        }) {
            self.cache_changed();
        }
        if self.preparing
            && self.download_generation.is_some_and(|generation| {
                !crate::engine::download_tracker::is_cancel_generation_current(generation)
            })
        {
            self.preparing = false;
            self.cancelled = true;
            self.download_generation = None;
        }
        if self.preparing
            && self
                .last_progress
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
            && !self.bounds().is_some_and(|bounds| {
                crate::engine::download_tracker::get_active_downloads()
                    .iter()
                    .any(|download| {
                        is_active_area_download(
                            &download.trigger,
                            download.status,
                            download.bounds,
                            bounds,
                        )
                    })
            })
        {
            self.preparing = false;
            self.download_generation = None;
            self.error = Some(
                "Preparation stopped with tiles still missing. Inspect failed transfers in Downloads, then retry."
                    .into(),
            );
        }
        let Some(rx) = &self.check_rx else { return };
        match rx.try_recv() {
            Ok((generation, stamp, report)) => {
                if generation != self.generation {
                    self.check_rx = None;
                    return;
                }
                if !stamp.is_current(terrain, land_cover)
                    || (!self.preparing && !stamp.contents_current())
                {
                    self.check_rx = None;
                    self.cache_changed();
                    return;
                }
                if self.report.is_some_and(|previous| {
                    report.terrain_missing < previous.terrain_missing
                        || report.land_cover_missing < previous.land_cover_missing
                }) {
                    self.last_progress = Some(Instant::now());
                }
                let done = !report.has_missing_tiles() && stamp.contents_current();
                self.report = Some(report);
                self.report_stamp = Some(stamp);
                self.check_rx = None;
                if done {
                    self.preparing = false;
                    self.download_generation = None;
                    self.error = None;
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.check_rx = None;
                self.preparing = false;
                self.download_generation = None;
                self.error = Some("Could not inspect the local cache. Try again.".into());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn cache_changed(&mut self) {
        self.report = None;
        self.report_stamp = None;
        self.preparing = false;
        self.download_generation = None;
        self.error = Some("The cache folder, cache contents, or terrain settings changed. Check availability again.".into());
    }

    /// While preparing, re-inspect the cache every 2 s (when no check is running) to track progress.
    pub(crate) fn needs_progress_check(&self) -> bool {
        self.preparing
            && self.check_rx.is_none()
            && self
                .last_check
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(2))
    }
}

#[cfg(test)]
mod tests {
    use super::{OfflineArea, OfflineAvailability, is_active_area_download};
    use crate::engine::download_tracker::{DownloadStatus, DownloadTrigger};
    use crate::engine::terrain::RasterBounds;

    #[test]
    fn unrelated_downloads_do_not_keep_area_preparation_active() {
        let selected = RasterBounds {
            west: -123.0,
            south: 37.0,
            east: -122.0,
            north: 38.0,
        };
        let inside = RasterBounds {
            west: -122.5,
            south: 37.2,
            east: -122.2,
            north: 37.8,
        };
        let elsewhere = RasterBounds {
            west: 10.0,
            south: 10.0,
            east: 11.0,
            north: 11.0,
        };
        assert!(is_active_area_download(
            &DownloadTrigger::UserRequestedArea,
            DownloadStatus::Running,
            inside,
            selected
        ));
        assert!(!is_active_area_download(
            &DownloadTrigger::UserRequestedArea,
            DownloadStatus::Running,
            elsewhere,
            selected
        ));
        assert!(!is_active_area_download(
            &DownloadTrigger::OnDemand,
            DownloadStatus::Running,
            inside,
            selected
        ));
        assert!(!is_active_area_download(
            &DownloadTrigger::UserRequestedArea,
            DownloadStatus::Failed,
            inside,
            selected
        ));
    }

    #[test]
    fn rejects_inverted_and_out_of_range_selection_before_download() {
        let mut area = OfflineArea {
            west: 5.0,
            east: 4.0,
            ..Default::default()
        };
        assert!(area.bounds().is_none());
        area.east = 6.0;
        area.north = 91.0;
        assert!(area.bounds().is_none());
        area.north = 1.0;
        assert!(area.bounds().is_some());
    }

    #[test]
    fn availability_requires_both_data_sets_without_a_cap() {
        let checked_at = std::time::Instant::now();
        assert!(
            OfflineAvailability {
                terrain_missing: 0,
                terrain_capped: false,
                land_cover_missing: 0,
                land_cover_capped: false,
                terrain_applicable: true,
                land_cover_applicable: true,
                checked_at,
            }
            .ready()
        );
        assert!(
            !OfflineAvailability {
                terrain_missing: 0,
                terrain_capped: false,
                land_cover_missing: 1,
                land_cover_capped: false,
                terrain_applicable: true,
                land_cover_applicable: true,
                checked_at,
            }
            .ready()
        );
        assert!(
            !OfflineAvailability {
                terrain_missing: 0,
                terrain_capped: true,
                land_cover_missing: 0,
                land_cover_capped: false,
                terrain_applicable: true,
                land_cover_applicable: true,
                checked_at,
            }
            .ready()
        );
    }

    #[test]
    fn empty_provider_plan_is_distinct_from_an_all_cached_area() {
        use crate::engine::{landcover::LandCoverManager, terrain::TerrainManager};
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                ..Default::default()
            },
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let bounds = RasterBounds {
            west: 20.0,
            east: 20.1,
            south: 1.0,
            north: 1.1,
        };
        assert_eq!(terrain.inspect_area_tiles(bounds), (0, false, false));
        assert_eq!(cover.inspect_nlcd_area(bounds), (0, false, false));
        let mut stamp = super::CacheStamp::capture(&terrain, &cover);
        let another_root = tempfile::tempdir().unwrap();
        let another_cover = LandCoverManager::new(Some(another_root.path().join("cover")));
        assert!(!stamp.is_current(&terrain, &another_cover));
        stamp.clears[0] ^= 1;
        assert!(!stamp.is_current(&terrain, &cover));
    }
}
