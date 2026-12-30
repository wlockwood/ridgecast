//! Observed preparation estimates. Source classes without evidence have no ETA.
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub(super) struct Work {
    pub cells: u64,
    pub nodes: u64,
}
impl Work {
    /// Coarse bucket: cells in 16x steps, nodes in 4x steps (log2 divided by 4 and 2). Samples
    /// are only reused within a bucket.
    fn class(self) -> (u32, u32) {
        (self.cells.max(1).ilog2() / 4, self.nodes.max(1).ilog2() / 2)
    }
    /// Single cost scalar: one node is weighted as 4096 cells.
    fn units(self) -> f64 {
        self.cells as f64 + self.nodes as f64 * 4096.0
    }
}
#[derive(Default)]
pub(super) struct PreparationEta {
    samples: HashMap<(u32, u32), Vec<f64>>,
}
/// Running sum of lower/upper second bounds; `calibrated` stays true only while every part came
/// from a calibrated performance estimate (observed ranges clear it).
pub(super) struct CombinedEta {
    lower: f64,
    upper: f64,
    calibrated: bool,
}
impl Default for CombinedEta {
    fn default() -> Self {
        Self {
            lower: 0.0,
            upper: 0.0,
            calibrated: true,
        }
    }
}
impl CombinedEta {
    pub fn add_calibrated(&mut self, estimate: &crate::performance::Estimate) {
        self.lower += estimate.lower_seconds;
        self.upper += estimate.upper_seconds;
        self.calibrated &= estimate.calibrated;
    }
    pub fn add_observed(&mut self, range: (u64, u64)) {
        self.lower += range.0 as f64;
        self.upper += range.1 as f64;
        self.calibrated = false;
    }
    /// Returns the whole-second range (lower rounded down, upper rounded up) and the calibrated flag.
    pub fn finish(self) -> ((u64, u64), bool) {
        (
            (self.lower.floor() as u64, self.upper.ceil() as u64),
            self.calibrated,
        )
    }
}
impl PreparationEta {
    /// Records a seconds-per-unit sample for the work's class, keeping the latest five. Ignores
    /// non-finite or non-positive durations.
    pub fn observe(&mut self, work: Work, seconds: f64) {
        if !seconds.is_finite() || seconds <= 0.0 || work.units() <= 0.0 {
            return;
        }
        let samples = self.samples.entry(work.class()).or_default();
        if samples.len() == 5 {
            samples.remove(0);
        }
        samples.push(seconds / work.units());
    }
    /// Total (lower, upper) seconds for `pending`: half the fastest observed rate to twice the
    /// slowest. `None` if any item's class has no samples (no evidence means no ETA).
    pub fn estimate(&self, pending: &[Work]) -> Option<(u64, u64)> {
        let mut lower = 0.0;
        let mut upper = 0.0;
        for &work in pending {
            let samples = self.samples.get(&work.class())?;
            lower += samples.iter().copied().reduce(f64::min)? * work.units() * 0.5;
            upper += samples.iter().copied().reduce(f64::max)? * work.units() * 2.0;
        }
        Some((lower.floor() as u64, upper.ceil() as u64))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preparation_eta_uses_matching_calibration_before_first_observed_build() {
        let mut range = CombinedEta::default();
        range.add_calibrated(&crate::performance::Estimate {
            seconds: 4.0,
            lower_seconds: 3.1,
            upper_seconds: 5.1,
            calibrated: true,
        });
        range.add_calibrated(&crate::performance::Estimate {
            seconds: 40.0,
            lower_seconds: 30.1,
            upper_seconds: 50.1,
            calibrated: true,
        });
        assert_eq!(range.finish(), ((33, 56), true));
        let mut mixed = CombinedEta::default();
        mixed.add_calibrated(&crate::performance::Estimate {
            seconds: 4.0,
            lower_seconds: 3.1,
            upper_seconds: 5.1,
            calibrated: true,
        });
        mixed.add_observed((2, 8));
        assert_eq!(mixed.finish(), ((5, 14), false));
    }
    #[test]
    fn preparation_eta_weights_work_classes_and_excludes_reused() {
        let small = Work {
            cells: 256 * 256,
            nodes: 1,
        };
        let large = Work {
            cells: 2048 * 2048,
            nodes: 8,
        };
        let mut eta = PreparationEta::default();
        eta.observe(small, 2.0);
        eta.observe(large, 40.0);
        let one = eta.estimate(&[large]).unwrap();
        let both = eta.estimate(&[large, small]).unwrap();
        assert!(both.0 > one.0 && both.1 > one.1);
        assert_eq!(
            eta.estimate(&[]),
            Some((0, 0)),
            "cached/reused work is absent from pending compilation"
        );
    }
    #[test]
    fn preparation_eta_marks_unmatched_work_rough() {
        let mut eta = PreparationEta::default();
        eta.observe(
            Work {
                cells: 256 * 256,
                nodes: 1,
            },
            2.0,
        );
        assert!(
            eta.estimate(&[Work {
                cells: 2048 * 2048,
                nodes: 8
            }])
            .is_none()
        );
        eta.observe(
            Work {
                cells: 2048 * 2048,
                nodes: 8,
            },
            f64::NAN,
        );
        assert!(
            eta.estimate(&[Work {
                cells: 2048 * 2048,
                nodes: 8
            }])
            .is_none()
        );
    }
}
