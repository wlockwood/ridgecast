//! Cheap preflight duration estimates, calibrated by completed CPU coverage work.

use crate::engine::propagation::PropagationModel;
use crate::jobs::CoverageAlgorithm;
use std::time::Duration;

/// Identifies a class of coverage work that shares one throughput rate. Rates are never
/// shared across keys because cost per unit differs by algorithm, model, and data sources.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CoverageTimingKey {
    pub algorithm: CoverageAlgorithm,
    pub model: PropagationModel,
    pub clutter: bool,
    pub measured_surface: bool,
}

/// Summed workload of a planned run. `units` is the cost measure the rates divide by; see
/// `CoverageWork::add_node` for what one unit means.
#[derive(Clone, Copy, Debug, Default)]
pub struct CoverageWork {
    pub nodes: usize,
    pub cells: f64,
    pub units: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct CoverageGeometry {
    pub range_m: f64,
    pub resolution_m: f64,
    pub angular_deg: f64,
}

impl CoverageGeometry {
    /// Match normal CoverageRun: each range has its own bounded node grid;
    /// requested spacing and angular step come from the full run settings.
    pub fn for_full_run(range_m: f64, requested_resolution_m: f64, angular_deg: f64) -> Self {
        Self {
            range_m,
            resolution_m: crate::coverage_run::node_grid_resolution_m(
                range_m,
                requested_resolution_m,
            )
            .meters(),
            angular_deg,
        }
    }

    fn valid(self, algorithm: CoverageAlgorithm) -> bool {
        self.range_m.is_finite()
            && self.range_m > 0.0
            && self.resolution_m.is_finite()
            && self.resolution_m > 0.0
            && (algorithm != CoverageAlgorithm::RadialSweep
                || (self.angular_deg.is_finite() && self.angular_deg > 0.0))
    }
}

impl CoverageWork {
    /// Adds one node's estimated cells and cost units. Nodes with a non-finite or non-positive
    /// range, or a non-finite resolution, are ignored so a bad row cannot poison the total.
    pub fn add_node(
        &mut self,
        range_m: f64,
        resolution_m: f64,
        angular_deg: f64,
        algorithm: CoverageAlgorithm,
    ) {
        if !range_m.is_finite() || range_m <= 0.0 || !resolution_m.is_finite() {
            return;
        }
        let resolution =
            crate::coverage_run::node_grid_resolution_m(range_m, resolution_m).meters();
        let cells = (std::f64::consts::PI * range_m.powi(2)
            / (crate::coverage_run::HEX_AREA_PER_RADIUS_SQUARED * resolution.powi(2)))
        .max(1.0);
        // One unit approximates the cost of a 100-sample profile. Vertex Grid
        // samples a disc (mean path length 2R/3); a sweep solves every prefix
        // of each ray, so its profile work grows with the sum of prefix lengths.
        let profile_work = match algorithm {
            CoverageAlgorithm::VertexGrid => {
                let points = ((range_m * 2.0 / 3.0 / 30.0).ceil()).clamp(10.0, 200.0);
                cells * points / 100.0
            }
            CoverageAlgorithm::RadialSweep => {
                let requested = (360.0 / angular_deg.max(0.1)).round();
                let useful = (std::f64::consts::TAU * range_m / (resolution * 0.5)).ceil();
                let rays = requested.min(useful.max(1.0)).min(720.0);
                let points = (range_m / 30.0).ceil().clamp(10.0, 200.0);
                rays * (points * (points + 1.0) / 2.0 - 3.0) / 100.0
            }
        };
        self.nodes += 1;
        self.cells += cells;
        self.units += profile_work + cells * 0.02;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CoverageTimingSample {
    pub key: CoverageTimingKey,
    pub units: f64,
    pub elapsed: Duration,
}

/// Preflight duration estimator: per-key rates learned from completed runs, a CPU-count
/// fallback, and synthetic benchmark baselines that are only trusted inside their scope.
pub struct CoverageEta {
    rates: Vec<(CoverageTimingKey, f64)>,
    fallback_rate: f64,
    benchmarks: Vec<(CoverageTimingKey, f64, CoverageCalibrationScope)>,
}

/// Synthetic warm-terrain calibration is intentionally narrower than a live run.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CoverageCalibrationScope {
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub min_range_m: f64,
    pub max_range_m: f64,
    pub min_resolution_m: f64,
    pub max_resolution_m: f64,
    #[serde(default)]
    pub angular_resolution_deg: Option<f64>,
}

impl CoverageCalibrationScope {
    fn contains(&self, geometry: CoverageGeometry, algorithm: CoverageAlgorithm) -> bool {
        geometry.valid(algorithm)
            && (self.min_range_m..=self.max_range_m).contains(&geometry.range_m)
            && (self.min_resolution_m..=self.max_resolution_m).contains(&geometry.resolution_m)
            && (algorithm != CoverageAlgorithm::RadialSweep
                || self
                    .angular_resolution_deg
                    .is_some_and(|measured| (measured - geometry.angular_deg).abs() < 1e-9))
    }
}

impl Default for CoverageEta {
    fn default() -> Self {
        // A deliberately coarse warm-terrain starting point, replaced by this
        // machine's measurements. Cap scaling: sampling and memory bandwidth
        // prevent throughput from growing indefinitely with logical CPU count.
        let workers = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
        Self {
            rates: Vec::new(),
            fallback_rate: 500.0 * workers as f64,
            benchmarks: Vec::new(),
        }
    }
}

impl CoverageEta {
    /// Returns `(seconds, measured)` for a run, or `None` when the work is empty or non-finite.
    /// `measured` is true only when every node geometry lies inside one benchmark's scope.
    pub fn estimate_calibrated_nodes(
        &self,
        key: CoverageTimingKey,
        work: CoverageWork,
        propagation: &crate::engine::propagation::PropagationSettings,
        geometries: &[CoverageGeometry],
    ) -> Option<(f64, bool)> {
        if work.nodes == 0
            || !work.units.is_finite()
            || !work.cells.is_finite()
            || work.units < 0.0
            || work.cells < 0.0
        {
            return None;
        }
        if geometries.len() != work.nodes || !propagation.itm_dsm.local_surfaces.is_empty() {
            return self.estimate(key, work);
        }
        let measured = self.benchmarks.iter().find(|(candidate, _, scope)| {
            *candidate == key
                && scope
                    .propagation
                    .matches_bare_earth_calibration(propagation)
                && geometries
                    .iter()
                    .all(|&geometry| scope.contains(geometry, key.algorithm))
        });
        if let Some((_, rate, _)) = measured {
            return Some((
                0.5 * work.nodes as f64 + work.cells / 200_000.0 + work.units / rate,
                true,
            ));
        }
        // All nodes contribute their real work even when one geometry lies
        // outside the probes. Its baseline can inform a rough estimate.
        if !key.measured_surface
            && geometries
                .iter()
                .all(|&geometry| geometry.valid(key.algorithm))
            && let Some((_, rate, _)) = self.benchmarks.iter().find(|(candidate, _, scope)| {
                candidate.algorithm == key.algorithm
                    && candidate.model == key.model
                    && scope
                        .propagation
                        .matches_bare_earth_calibration(propagation)
            })
        {
            return Some((
                0.5 * work.nodes as f64
                    + work.cells / 200_000.0
                    + if key.clutter { 2.0 } else { 1.0 } * work.units / rate,
                false,
            ));
        }
        self.estimate(key, work)
    }
    pub(crate) fn clear_calibration(&mut self) {
        self.benchmarks.clear();
    }

    /// Stores a benchmark rate (units per second) for `key` and the active model settings
    /// in `scope`, replacing any earlier one. Returns false and stores nothing for invalid
    /// input, or for clutter/measured-surface keys, which benchmarks do not model.
    pub fn install_calibration(
        &mut self,
        key: CoverageTimingKey,
        rate: f64,
        scope: CoverageCalibrationScope,
    ) -> bool {
        let valid_bound =
            |low: f64, high: f64| low.is_finite() && high.is_finite() && low > 0.0 && high >= low;
        if !rate.is_finite()
            || rate <= 0.0
            || rate > 1e12
            || key.clutter
            || key.measured_surface
            || !valid_bound(scope.min_range_m, scope.max_range_m)
            || !valid_bound(scope.min_resolution_m, scope.max_resolution_m)
            || scope
                .angular_resolution_deg
                .is_some_and(|angle| !angle.is_finite() || angle <= 0.0)
            || (key.algorithm == CoverageAlgorithm::RadialSweep
                && scope.angular_resolution_deg.is_none())
        {
            return false;
        }
        if let Some(existing) = self.benchmarks.iter_mut().find(|(candidate, _, previous)| {
            *candidate == key
                && previous
                    .propagation
                    .matches_bare_earth_calibration(&scope.propagation)
        }) {
            *existing = (key, rate, scope);
        } else {
            self.benchmarks.push((key, rate, scope));
        }
        true
    }

    /// Single-node compatibility API. A radial estimate without its angular
    /// geometry remains rough; full runs should use `estimate_calibrated_nodes`.
    pub fn estimate_calibrated(
        &self,
        key: CoverageTimingKey,
        work: CoverageWork,
        propagation: &crate::engine::propagation::PropagationSettings,
        range_m: f64,
        resolution_m: f64,
    ) -> Option<(f64, bool)> {
        self.estimate_calibrated_nodes(
            key,
            work,
            propagation,
            &[CoverageGeometry {
                range_m,
                resolution_m,
                angular_deg: f64::NAN,
            }],
        )
    }

    /// Folds a completed run into the key's rate as an even blend with the previous rate.
    /// Runs under 0.1 s are ignored because setup noise dominates their timing.
    pub fn observe(&mut self, sample: CoverageTimingSample) {
        let seconds = sample.elapsed.as_secs_f64();
        if !sample.units.is_finite() || sample.units <= 0.0 || seconds < 0.1 {
            return;
        }
        let rate = sample.units / seconds;
        if !rate.is_finite() || rate <= 0.0 {
            return;
        }
        if let Some((_, previous)) = self.rates.iter_mut().find(|(key, _)| *key == sample.key) {
            *previous = *previous * 0.5 + rate * 0.5;
        } else {
            self.rates.push((sample.key, rate));
        }
    }

    /// Estimates from learned rates, else the CPU-count fallback (halved for clutter).
    /// Returns `(seconds, measured)` where `measured` means a learned rate was used.
    pub fn estimate(&self, key: CoverageTimingKey, work: CoverageWork) -> Option<(f64, bool)> {
        if work.nodes == 0
            || !work.units.is_finite()
            || !work.cells.is_finite()
            || work.units < 0.0
            || work.cells < 0.0
        {
            return None;
        }
        let measured = self.rates.iter().find(|(candidate, _)| *candidate == key);
        // Vertex Grid distributes profiles across workers. Full CPU sweeps
        // gather terrain in parallel but solve their ray prefixes sequentially.
        let fallback = match key.algorithm {
            CoverageAlgorithm::VertexGrid => self.fallback_rate,
            CoverageAlgorithm::RadialSweep => self.fallback_rate.min(500.0),
        };
        let rate = measured.map_or(
            fallback / if key.clutter { 2.0 } else { 1.0 },
            |(_, rate)| *rate,
        );
        // Account for setup and merging even when the solve itself is tiny.
        let seconds = 0.5 * work.nodes as f64 + work.cells / 200_000.0 + work.units / rate;
        Some((seconds, measured.is_some()))
    }
}

/// Formats a duration as a coarse `~` label, rounding up so the estimate is never optimistic.
pub fn format_coverage_eta(seconds: f64) -> String {
    let quantum = if seconds < 10.0 {
        1.0
    } else if seconds < 60.0 {
        5.0
    } else if seconds < 3600.0 {
        10.0
    } else {
        60.0
    };
    let rounded = ((seconds.max(1.0) / quantum).ceil() * quantum) as u64;
    if rounded < 60 {
        format!("~{rounded}s")
    } else if rounded < 3600 {
        if rounded.is_multiple_of(60) {
            format!("~{}m", rounded / 60)
        } else {
            format!("~{}m {:02}s", rounded / 60, rounded % 60)
        }
    } else if rounded.is_multiple_of(3600) {
        format!("~{}h", rounded / 3600)
    } else {
        format!("~{}h {:02}m", rounded / 3600, (rounded % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> CoverageTimingKey {
        CoverageTimingKey {
            algorithm: CoverageAlgorithm::VertexGrid,
            model: PropagationModel::ItmLongleyRice,
            clutter: false,
            measured_surface: false,
        }
    }

    #[test]
    fn durations_are_readable_in_seconds_minutes_and_hours() {
        for (seconds, expected) in [
            (5.0, "~5s"),
            (30.0, "~30s"),
            (300.0, "~5m"),
            (95.0, "~1m 40s"),
            (3600.0, "~1h"),
        ] {
            assert_eq!(format_coverage_eta(seconds), expected);
        }
    }

    #[test]
    fn finer_grids_take_longer_without_exceeding_engine_limits() {
        let mut coarse = CoverageWork::default();
        coarse.add_node(5000.0, 100.0, 1.0, CoverageAlgorithm::VertexGrid);
        let mut fine = CoverageWork::default();
        fine.add_node(5000.0, 50.0, 1.0, CoverageAlgorithm::VertexGrid);
        assert!((fine.units / coarse.units - 4.0).abs() < 1e-6);
        let fine_cells = fine.cells;
        fine.add_node(500_000.0, 1.0, 1.0, CoverageAlgorithm::VertexGrid);
        assert!((fine.cells - fine_cells - 250_000.0).abs() < 1e-7);
    }

    #[test]
    fn radial_estimate_follows_ray_count_and_the_ray_cap() {
        let work = |angular| {
            let mut work = CoverageWork::default();
            work.add_node(30_000.0, 100.0, angular, CoverageAlgorithm::RadialSweep);
            work
        };
        assert!(work(1.0).units > work(5.0).units * 4.0);
        assert_eq!(work(0.5).units, work(0.01).units);
    }

    #[test]
    fn measured_runs_calibrate_the_matching_settings_only() {
        let mut eta = CoverageEta::default();
        eta.observe(CoverageTimingSample {
            key: key(),
            units: 1000.0,
            elapsed: Duration::from_secs(10),
        });
        let work = CoverageWork {
            nodes: 1,
            cells: 0.0,
            units: 3000.0,
        };
        let (seconds, calibrated) = eta.estimate(key(), work).unwrap();
        assert!(calibrated);
        assert!((seconds - 30.5).abs() < 0.01);
        for other in [
            CoverageTimingKey {
                algorithm: CoverageAlgorithm::RadialSweep,
                ..key()
            },
            CoverageTimingKey {
                model: PropagationModel::ItuRP1812,
                ..key()
            },
            CoverageTimingKey {
                clutter: true,
                ..key()
            },
            CoverageTimingKey {
                measured_surface: true,
                ..key()
            },
        ] {
            assert!(!eta.estimate(other, work).unwrap().1);
        }
    }

    #[test]
    fn cache_only_and_invalid_samples_do_not_poison_the_rate() {
        let mut eta = CoverageEta::default();
        for (units, elapsed) in [
            (0.0, 1.0),
            (100.0, 0.0),
            (f64::INFINITY, 1.0),
            (f64::NAN, 1.0),
            (f64::MAX, 0.1),
        ] {
            eta.observe(CoverageTimingSample {
                key: key(),
                units,
                elapsed: Duration::from_secs_f64(elapsed),
            });
        }
        let work = CoverageWork {
            nodes: 1,
            cells: 100.0,
            units: 100.0,
        };
        let (seconds, calibrated) = eta.estimate(key(), work).unwrap();
        assert!(seconds.is_finite() && seconds > 0.0);
        assert!(!calibrated);
        assert_eq!(eta.estimate(key(), CoverageWork::default()), None);
    }

    #[test]
    fn radial_fallback_does_not_assume_parallel_prefix_solves() {
        let eta = CoverageEta {
            rates: Vec::new(),
            fallback_rate: 4000.0,
            benchmarks: Vec::new(),
        };
        let work = CoverageWork {
            nodes: 1,
            cells: 0.0,
            units: 8000.0,
        };
        assert_eq!(eta.estimate(key(), work), Some((2.5, false)));
        let radial = CoverageTimingKey {
            algorithm: CoverageAlgorithm::RadialSweep,
            ..key()
        };
        assert_eq!(eta.estimate(radial, work), Some((16.5, false)));
    }

    #[test]
    fn synthetic_calibration_applies_only_to_matching_settings_and_envelope() {
        let propagation = crate::engine::propagation::PropagationSettings::default();
        let scope = CoverageCalibrationScope {
            propagation: propagation.clone(),
            min_range_m: 1000.0,
            max_range_m: 30_000.0,
            min_resolution_m: 30.0,
            max_resolution_m: 500.0,
            angular_resolution_deg: None,
        };
        let mut eta = CoverageEta::default();
        assert!(eta.install_calibration(key(), 100.0, scope.clone()));
        let work = CoverageWork {
            nodes: 1,
            cells: 0.0,
            units: 3000.0,
        };
        assert_eq!(
            eta.estimate_calibrated(key(), work, &propagation, 5000.0, 100.0),
            Some((30.5, true))
        );
        let mut other_settings = propagation.clone();
        other_settings.itm.reliability_percent = 90.0;
        for (settings, range, resolution) in [
            (&other_settings, 5000.0, 100.0),
            (&propagation, 50_000.0, 100.0),
            (&propagation, 5000.0, 1.0),
        ] {
            assert!(
                !eta.estimate_calibrated(key(), work, settings, range, resolution)
                    .unwrap()
                    .1
            );
        }
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(!eta.install_calibration(key(), rate, scope.clone()));
        }
        assert!(!eta.install_calibration(
            CoverageTimingKey {
                clutter: true,
                ..key()
            },
            100.0,
            scope
        ));
    }

    #[test]
    fn timing_keys_roundtrip_without_changing_work_family() {
        let json = serde_json::to_string(&key()).unwrap();
        assert_eq!(
            serde_json::from_str::<CoverageTimingKey>(&json).unwrap(),
            key()
        );
    }

    #[test]
    fn aggregate_benchmark_requires_every_node_inside_the_measured_geometry() {
        let propagation = crate::engine::propagation::PropagationSettings::default();
        let mut eta = CoverageEta::default();
        let scope = CoverageCalibrationScope {
            propagation: propagation.clone(),
            min_range_m: 3000.0,
            max_range_m: 10_000.0,
            min_resolution_m: 50.0,
            max_resolution_m: 200.0,
            angular_resolution_deg: None,
        };
        assert!(eta.install_calibration(key(), 1000.0, scope));
        let geometries = [
            CoverageGeometry {
                range_m: 5000.0,
                resolution_m: 100.0,
                angular_deg: 10.0,
            },
            CoverageGeometry {
                range_m: 25_000.0,
                resolution_m: 100.0,
                angular_deg: 10.0,
            },
        ];
        let mut work = CoverageWork::default();
        for geometry in geometries {
            work.add_node(
                geometry.range_m,
                geometry.resolution_m,
                geometry.angular_deg,
                key().algorithm,
            );
        }
        assert!(
            !eta.estimate_calibrated_nodes(key(), work, &propagation, &geometries)
                .unwrap()
                .1
        );
        let geometries = [
            geometries[0],
            CoverageGeometry {
                range_m: 5000.0,
                resolution_m: 500.0,
                angular_deg: 10.0,
            },
        ];
        assert!(
            !eta.estimate_calibrated_nodes(key(), work, &propagation, &geometries)
                .unwrap()
                .1
        );
    }

    #[test]
    fn radial_benchmark_requires_the_measured_angular_step_on_every_node() {
        let propagation = crate::engine::propagation::PropagationSettings::default();
        let mut eta = CoverageEta::default();
        let radial_key = CoverageTimingKey {
            algorithm: CoverageAlgorithm::RadialSweep,
            ..key()
        };
        assert!(eta.install_calibration(
            radial_key,
            1000.0,
            CoverageCalibrationScope {
                propagation: propagation.clone(),
                min_range_m: 3000.0,
                max_range_m: 10_000.0,
                min_resolution_m: 50.0,
                max_resolution_m: 200.0,
                angular_resolution_deg: Some(10.0),
            }
        ));
        let mut geometry = CoverageGeometry {
            range_m: 5000.0,
            resolution_m: 100.0,
            angular_deg: 10.0,
        };
        let mut work = CoverageWork::default();
        work.add_node(
            geometry.range_m,
            geometry.resolution_m,
            geometry.angular_deg,
            radial_key.algorithm,
        );
        assert!(
            eta.estimate_calibrated_nodes(radial_key, work, &propagation, &[geometry])
                .unwrap()
                .1
        );
        geometry.angular_deg = 1.0;
        assert!(
            !eta.estimate_calibrated_nodes(radial_key, work, &propagation, &[geometry])
                .unwrap()
                .1
        );
    }
}
