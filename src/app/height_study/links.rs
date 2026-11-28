//! The studied transmitter's links at each height, solved by the same engine as the network's.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui;

use crate::graph::link_results::{PairOutcome, UnavailableReason};
use crate::graph::models::NodeId;
use crate::jobs::{CalcMessage, Wake};
use crate::link_solve::LinkSolve;

/// Messages applied per UI frame, so a large network cannot stall one.
const MESSAGES_PER_FRAME: usize = 256;

/// `(source, target)` of one link direction.
type Direction = (NodeId, NodeId);

/// A direction that met the study's SNR threshold.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct HeightLink {
    pub source: NodeId,
    pub target: NodeId,
    pub snr_db: f64,
}

/// The solve's findings at one height.
#[derive(Debug, Default)]
pub(super) struct HeightLinks {
    pub links: Vec<HeightLink>,
    /// Directions the model could not evaluate.
    pub unknown: Vec<Direction>,
    /// At least one estimate used missing or substitute source data.
    pub incomplete: bool,
}

/// How many other radios the transmitter links with at one height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LinkTotal {
    /// Radios linked in at least one direction.
    pub radios: usize,
    /// Radios linked in both directions.
    pub two_way: usize,
}

impl HeightLinks {
    pub(super) fn total(&self, transmitter: NodeId) -> LinkTotal {
        let heard: HashSet<_> = self
            .links
            .iter()
            .filter(|link| link.source == transmitter)
            .map(|link| link.target)
            .collect();
        let hears: HashSet<_> = self
            .links
            .iter()
            .filter(|link| link.target == transmitter)
            .map(|link| link.source)
            .collect();
        LinkTotal {
            radios: heard.union(&hears).count(),
            two_way: heard.intersection(&hears).count(),
        }
    }
}

/// Drops every direction that was unevaluated at any height from all heights, so missing data
/// never reads as a gained or lost link. Returns how many directions that was.
pub(super) fn exclude_unknown(frames: &mut [HeightLinks]) -> usize {
    let unknown: HashSet<Direction> = frames
        .iter()
        .flat_map(|frame| frame.unknown.iter().copied())
        .collect();
    for frame in frames {
        frame
            .links
            .retain(|link| !unknown.contains(&(link.source, link.target)));
    }
    unknown.len()
}

/// How a link differs between the lower and the higher height.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LinkChange {
    // Declaration order is paint order: changes are drawn over unchanged links.
    Kept,
    Lost,
    Gained,
}

impl LinkChange {
    pub(crate) fn color(self) -> egui::Color32 {
        let (r, g, b, _) = match self {
            Self::Kept => (235, 235, 235, 255),
            Self::Lost => super::HEIGHT_LOSS_COLOR,
            Self::Gained => super::HEIGHT_GAIN_COLOR,
        };
        egui::Color32::from_rgb(r, g, b)
    }
}

/// A link of the last two-height comparison, with endpoints captured when the study started.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImpactLink {
    pub source: NodeId,
    pub target: NodeId,
    /// `(latitude, longitude)`.
    pub from: (f64, f64),
    pub to: (f64, f64),
    pub change: LinkChange,
}

/// The transmitter's links for the impact map.
#[derive(Debug)]
pub(crate) struct ImpactLinks {
    pub transmitter: NodeId,
    /// In paint order.
    pub links: Vec<ImpactLink>,
}

impl ImpactLinks {
    /// Whether the impact map's links stand in for the network link `source` → `target`.
    pub(crate) fn replaces(&self, source: NodeId, target: NodeId) -> bool {
        source == self.transmitter || target == self.transmitter
    }
}

/// Classifies every direction present at either height. `positions` maps each radio to
/// `(latitude, longitude)`.
pub(super) fn compare(
    transmitter: NodeId,
    lower: &HeightLinks,
    higher: &HeightLinks,
    positions: &HashMap<NodeId, (f64, f64)>,
) -> ImpactLinks {
    let directions = |frame: &HeightLinks| -> HashSet<Direction> {
        frame
            .links
            .iter()
            .map(|link| (link.source, link.target))
            .collect()
    };
    let (before, after) = (directions(lower), directions(higher));
    let mut links: Vec<_> = before
        .union(&after)
        .filter_map(|&(source, target)| {
            let change = match (
                before.contains(&(source, target)),
                after.contains(&(source, target)),
            ) {
                (true, true) => LinkChange::Kept,
                (true, false) => LinkChange::Lost,
                _ => LinkChange::Gained,
            };
            Some(ImpactLink {
                source,
                target,
                from: *positions.get(&source)?,
                to: *positions.get(&target)?,
                change,
            })
        })
        .collect();
    links.sort_by_key(|link| (link.change, link.source, link.target));
    ImpactLinks { transmitter, links }
}

/// One height's link solve, running on its own thread. Dropping it cancels the solve.
pub(super) struct LinkJob {
    rx: Receiver<CalcMessage>,
    cancel: Arc<AtomicBool>,
    found: HeightLinks,
    /// `(solved, total)` link directions, once the solver has reported them.
    pub progress: Option<(usize, usize)>,
}

pub(super) enum LinkPoll {
    Pending,
    Finished(HeightLinks),
    /// The solver ended without finishing.
    Stopped,
}

impl LinkJob {
    /// `downloads` follows the download tracker's convention: 1 while the study is live.
    pub(super) fn start(solve: LinkSolve, downloads: Arc<AtomicU64>, wake: Wake) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let solve = solve.with_cancel(cancel.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let finished = wake.clone();
            crate::engine::download_tracker::with_task_cancellation(downloads, || {
                solve.run(tx, wake);
            });
            finished.notify();
        });
        Self::receiving(rx, cancel)
    }

    fn receiving(rx: Receiver<CalcMessage>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            rx,
            cancel,
            found: HeightLinks::default(),
            progress: None,
        }
    }

    pub(super) fn poll(&mut self) -> LinkPoll {
        for _ in 0..MESSAGES_PER_FRAME {
            match self.rx.try_recv() {
                Ok(CalcMessage::PartialResult(links)) => {
                    self.found
                        .links
                        .extend(links.into_iter().map(|link| HeightLink {
                            source: link.source_id,
                            target: link.target_id,
                            snr_db: link.snr_db,
                        }));
                }
                Ok(CalcMessage::LinkCacheRecords(records)) => {
                    for record in records {
                        match record.outcome {
                            PairOutcome::Unavailable {
                                reason: UnavailableReason::IncompleteData,
                            } => self.found.incomplete = true,
                            PairOutcome::Unavailable { .. } => {
                                self.found.unknown.push((record.source, record.target));
                            }
                            _ => {}
                        }
                    }
                }
                Ok(CalcMessage::Progress(done, total, _)) => self.progress = Some((done, total)),
                Ok(CalcMessage::Finished) => {
                    return LinkPoll::Finished(std::mem::take(&mut self.found));
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => return LinkPoll::Pending,
                Err(TryRecvError::Disconnected) => return LinkPoll::Stopped,
            }
        }
        LinkPoll::Pending
    }
}

impl Drop for LinkJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(directions: &[Direction]) -> HeightLinks {
        HeightLinks {
            links: directions
                .iter()
                .map(|&(source, target)| HeightLink {
                    source,
                    target,
                    snr_db: 5.0,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn totals_count_radios_once_and_report_two_way_pairs() {
        // Radio 2 is two-way, 3 only hears the transmitter, 4 is only heard by it.
        let links = frame(&[(1, 2), (2, 1), (1, 3), (4, 1)]);
        assert_eq!(
            links.total(1),
            LinkTotal {
                radios: 3,
                two_way: 1
            }
        );
        assert_eq!(frame(&[]).total(1), LinkTotal::default());
    }

    #[test]
    fn a_direction_unknown_at_one_height_is_excluded_from_every_height() {
        let mut lower = frame(&[(1, 2)]);
        lower.unknown.push((1, 3));
        let mut frames = [lower, frame(&[(1, 2), (1, 3), (3, 1)])];
        assert_eq!(exclude_unknown(&mut frames), 1);
        assert_eq!(frames[1].links.len(), 2);
        assert!(!frames[1].links.iter().any(|link| link.target == 3));
    }

    #[test]
    fn comparison_classifies_directions_and_paints_changes_last() {
        let positions = HashMap::from([(1, (0.0, 0.0)), (2, (1.0, 1.0)), (3, (2.0, 2.0))]);
        let impact = compare(
            1,
            &frame(&[(1, 2), (3, 1)]),
            &frame(&[(1, 2), (1, 3)]),
            &positions,
        );
        let found: Vec<_> = impact
            .links
            .iter()
            .map(|link| (link.source, link.target, link.change))
            .collect();
        assert_eq!(
            found,
            vec![
                (1, 2, LinkChange::Kept),
                (3, 1, LinkChange::Lost),
                (1, 3, LinkChange::Gained),
            ]
        );
        assert!(impact.replaces(3, 1) && impact.replaces(1, 9));
        assert!(!impact.replaces(2, 3));
    }

    /// Runs the real solver over flat local terrain, as the study does for one height.
    fn solve_flat_pair(cutoff_db: f64, antenna_height_m: f64) -> HeightLinks {
        use crate::engine::download_tracker::with_cached_downloads_only;
        use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
        use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
        use crate::engine::population::PopulationManager;
        use crate::engine::terrain::{
            RasterBounds, TerrainManager, TerrainManagerConfig, TerrainStorage, TerrainTile,
        };

        let root = tempfile::tempdir().unwrap();
        let source = LocalRasterSource {
            sha256: "a".repeat(64),
            name: "Flat terrain fixture".into(),
            original_path: root.path().join("flat.tif"),
            cached_path: root.path().join("flat.tif"),
            role: RasterRole::BareEarthDem,
            bounds: RasterBounds {
                south: 47.0,
                north: 48.0,
                west: -123.0,
                east: -122.0,
            },
            width: 2,
            height: 2,
            vertical_units: "m".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            TerrainManagerConfig {
                local_dem_sources: vec![source.clone()],
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        ));
        terrain
            .local_source_store()
            .insert(LocalRaster {
                tile: Arc::new(TerrainTile {
                    bounds: source.bounds,
                    width: 2,
                    height: 2,
                    storage: TerrainStorage::Dense(vec![100.0; 4]),
                }),
                source,
            })
            .unwrap();
        let mut transmitter = crate::graph::models::NodeProfile::default().resolve(None);
        transmitter.id = 1;
        transmitter.lat = 47.5;
        transmitter.lon = -122.5;
        transmitter.node_type = crate::graph::models::NodeType::Repeater;
        transmitter.antenna_height_agl = antenna_height_m;
        let mut peer = transmitter.clone();
        peer.id = 2;
        peer.lon += 0.001;
        let solve = LinkSolve {
            cache: None,
            nodes: vec![transmitter, peer],
            target: Some(1),
            frequency_mhz: 915.0,
            snr_marginal_db: cutoff_db,
            ambient_noise: Default::default(),
            propagation: Default::default(),
            land_cover_config: LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            terrain,
            land_cover: Arc::new(LandCoverManager::new(Some(root.path().join("landcover")))),
            population: Arc::new(PopulationManager::with_sources(
                Some(root.path().join("population")),
                Vec::new(),
            )),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: String::new(),
            cancel: None,
            saved_links: None,
        };
        // Solved on this thread so downloads can be refused without the process-wide offline
        // switch, which other tests running alongside would see.
        let (tx, rx) = std::sync::mpsc::channel();
        with_cached_downloads_only(|| solve.run(tx, Wake::noop()));
        let mut job = LinkJob::receiving(rx, Arc::new(AtomicBool::new(false)));
        loop {
            match job.poll() {
                LinkPoll::Finished(found) => return found,
                LinkPoll::Stopped => panic!("the solve stopped early"),
                LinkPoll::Pending => {}
            }
        }
    }

    #[test]
    fn a_real_solve_reports_both_directions_that_meet_the_threshold() {
        let usable = solve_flat_pair(-1_000.0, 10.0);
        assert_eq!(
            usable.total(1),
            LinkTotal {
                radios: 1,
                two_way: 1
            }
        );
        assert!(usable.unknown.is_empty());
        assert_eq!(
            solve_flat_pair(1_000.0, 10.0).total(1),
            LinkTotal::default()
        );
        // The studied height reaches the solver: raising the antenna changes the estimate.
        let snr = |found: &HeightLinks| found.links[0].snr_db;
        let low = solve_flat_pair(-1_000.0, 0.5);
        assert!((snr(&low) - snr(&usable)).abs() > 0.01);
    }

    #[test]
    fn a_solve_that_ends_early_is_not_a_zero_link_result() {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut job = LinkJob::receiving(rx, cancel.clone());
        tx.send(CalcMessage::Progress(1, 4, String::new())).unwrap();
        assert!(matches!(job.poll(), LinkPoll::Pending));
        assert_eq!(job.progress, Some((1, 4)));
        drop(tx);
        assert!(matches!(job.poll(), LinkPoll::Stopped));
        drop(job);
        assert!(cancel.load(Ordering::Acquire));
    }
}
