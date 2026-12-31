//! Parallelization Engine
//!
//! This module leverages the Rayon crate to distribute computationally intensive
//! RF propagation calculations across multiple CPU cores. Radio propagation models
//! like ITM (Longley-Rice) require evaluating hundreds of thousands to millions of
//! point-to-point links (e.g., when generating a coverage heat map). These calculations
//! are "embarrassingly parallel" as the path loss of one link does not depend on
//! the outcome of any other link.

use super::propagation::{ProfileResult, PropagationSettings};
use rayon::prelude::*;

/// Cancellation generation shared by a coverage worker and the UI. A batch
/// returns only complete, ordered results belonging to this generation.
pub(crate) struct CoverageGeneration<'a> {
    pub current: &'a std::sync::atomic::AtomicU64,
    pub version: u64,
}

impl CoverageGeneration<'_> {
    pub fn is_current(&self) -> bool {
        self.current.load(std::sync::atomic::Ordering::Relaxed) == self.version
    }

    /// Evaluates `count` paths in parallel and returns their results in index order. `None`
    /// if the generation is superseded at any point (checked before every path and after the
    /// batch) or any path returns `None`; partial results are discarded, never returned.
    pub fn map<T: Send>(
        &self,
        count: usize,
        evaluate: impl Fn(usize) -> Option<T> + Sync + Send,
    ) -> Option<Vec<T>> {
        if !self.is_current() {
            return None;
        }
        let results = (0..count)
            .into_par_iter()
            .map(|index| self.is_current().then(|| evaluate(index)).flatten())
            .collect::<Option<Vec<T>>>()?;
        self.is_current().then_some(results)
    }
}

/// Represents the physical and electrical parameters for a single point-to-point radio link.
///
/// This structure packages all the necessary inputs required by the ITM engine
/// to perform a path loss calculation over a specific terrain path.
pub struct LinkProfile {
    /// Clutter height above bare earth at each profile step, metres, when available.
    pub clutter_profile: Option<Vec<f64>>,
    /// A unique identifier for this link, useful for mapping results back to spatial coordinates.
    pub id: usize,
    /// The operating frequency in Megahertz (MHz). Free space path loss increases logarithmically with frequency.
    pub freq_mhz: f64,
    /// Transmitter antenna height in meters passed to the model. Equals `tx_height_agl_m`
    /// unless legacy clutter-effective heights are in use.
    pub tx_height_m: f64,
    /// Receiver antenna height in meters passed to the model; see `tx_height_m`.
    pub rx_height_m: f64,
    /// Physical transmitter antenna height above local ground. This differs
    /// from `tx_height_m` when legacy clutter-effective heights are used.
    pub tx_height_agl_m: f64,
    /// Physical receiver antenna height above local ground.
    pub rx_height_agl_m: f64,
    /// The horizontal distance between elevation points in the profile, in meters.
    pub step_m: f64,
    /// The terrain elevation profile array, representing ground height above sea level at each step.
    pub elevation_profile: Vec<f64>,
    /// Transmitter clutter height in meters.
    pub tx_clutter_m: f64,
    /// Receiver clutter height in meters.
    pub rx_clutter_m: f64,
    /// Transmitter land cover class.
    pub tx_class: u8,
    /// Receiver land cover class.
    pub rx_class: u8,
    /// Geographic endpoints as `(latitude, longitude)`. Present for an explicit
    /// link validation; bulk coverage profiles intentionally omit them.
    pub endpoints: Option<[(f64, f64); 2]>,
}

/// Stores the fully evaluated properties of a radio link, including the computed path loss.
///
/// Currently serves as a container for richer link metadata compared to the basic `ProfileResult`.
#[derive(Clone)]
pub struct LinkEvaluation {
    /// Settings retained for subsequent antenna-height trials.
    pub propagation: PropagationSettings,
    /// Measured/categorical use and cache state for this exact calculation.
    pub surface_status: crate::engine::itm_dsm::SurfaceStatus,
    /// The total computed path loss in decibels (dB), incorporating free space loss and terrain effects.
    pub path_loss_db: f64,
    /// The total length of the link in meters.
    pub distance_m: f64,
    /// The elevation profile fed to the propagation model. Bare earth: clutter
    /// obstructs as traversal loss now rather than by raising the terrain, so
    /// this matches `terrain_profile`.
    pub profile: Vec<f64>,
    /// The raw terrain elevation profile without clutter.
    pub terrain_profile: Vec<f64>,
    /// Clutter height above bare earth at each step — measured `DSM - DTM`
    /// where LiDAR covers the path, the categorical land-cover height
    /// elsewhere. The only record of the surface, since it is no longer folded
    /// into `profile`.
    pub clutter_profile: Vec<f64>,
    /// The raw land cover classes.
    pub landcover_classes: Vec<u8>,
    /// Additional loss caused by land cover clutter.
    pub landcover_loss_db: f64,
    /// The transmitting antenna height (AGL) in meters.
    pub tx_height_m: f64,
    /// The receiving antenna height (AGL) in meters.
    pub rx_height_m: f64,
    /// The operating frequency in MHz.
    pub freq_mhz: f64,
    /// A user-friendly summary of the terrain data sources used.
    pub terrain_source_summary: String,
    /// Counts fallback elevation samples even when rounding hides their share.
    pub fallback_samples: usize,
    /// Which model produced `path_loss_db`.
    pub provenance: crate::engine::propagation::PredictionProvenance,
}

impl LinkEvaluation {
    /// Elevation angle in degrees of the straight ray from transmitter to receiver antenna
    /// (terrain ends plus antenna heights, flat-Earth geometry). NaN if the profile is empty.
    pub fn geometric_ray_elevation_deg(&self) -> f64 {
        crate::graph::models::ray_elevation_deg(
            self.terrain_profile.first().copied().unwrap_or(f64::NAN) + self.tx_height_m,
            self.terrain_profile.last().copied().unwrap_or(f64::NAN) + self.rx_height_m,
            self.distance_m,
        )
    }
}

/// Calculates path loss for multiple links concurrently using Rayon.
///
/// This function utilizes Rayon's parallel iterators (`par_iter`) to distribute the workload
/// across the available CPU cores. Rayon employs a work-stealing thread pool, which ensures
/// efficient load balancing even if some ITM calculations take longer than others (e.g.,
/// due to complex diffraction over highly irregular terrain).
///
/// # Arguments
///
/// * `links` - A slice of `LinkProfile` objects representing the connections to evaluate.
///
/// # Returns
///
/// A vector of `ProfileResult` objects corresponding 1:1 with the input `links`.
pub fn calculate_links_parallel(links: &[LinkProfile]) -> Vec<ProfileResult> {
    calculate_links_parallel_with_settings(links, &crate::engine::propagation::settings())
}

/// Evaluates the entire batch with one captured model, including Rayon workers.
///
/// Runs serially for a single link or on the main (UI) thread, which must not join the pool.
/// Results are in the same order as `links`.
pub fn calculate_links_parallel_with_settings(
    links: &[LinkProfile],
    settings: &PropagationSettings,
) -> Vec<ProfileResult> {
    if links.len() <= 1 || crate::engine::terrain::is_main_thread() {
        return links
            .iter()
            .map(|link| calculate_link(link, settings))
            .collect();
    }

    // Par_iter uses Rayon's parallel thread pool under the hood.
    // By default, it scales to the number of physical cores available on the system.
    links
        .par_iter()
        // Chunk size: process at least 10 links per thread before seeking work from the queue.
        // This minimizes the synchronization overhead inherent in task dispatching,
        // which is crucial since individual ITM calculations are relatively fast.
        .with_min_len(10)
        .map(|link| calculate_link(link, settings))
        // Collects results from all threads back into a single, ordered Vector.
        .collect()
}

/// Evaluates one profile with the batch's captured path-profile model.
///
/// External LiDAR/PDAL work is deliberately absent. Surface preparation is
/// completed and cached before a profile reaches this Rayon worker; evaluation
/// here is only the selected ITM or terrain-diffraction kernel.
fn calculate_link(link: &LinkProfile, settings: &PropagationSettings) -> ProfileResult {
    if matches!(
        settings.model.coverage_model(),
        crate::engine::propagation::PropagationModel::ItuRP1812
            | crate::engine::propagation::PropagationModel::ItuRP1812Complete
    ) {
        return crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
            settings,
            link.freq_mhz,
            link.tx_height_m,
            link.rx_height_m,
            link.step_m,
            &link.elevation_profile,
            crate::engine::propagation::TerminalContext {
                receiver_at_start: false,
                endpoints: link.endpoints,
                clutter_profile: link.clutter_profile.as_deref(),
                tx_height_agl_m: link.tx_height_agl_m,
                rx_height_agl_m: link.rx_height_agl_m,
                tx_clutter_m: link.tx_clutter_m,
                rx_clutter_m: link.rx_clutter_m,
            },
        );
    }

    super::propagation::calculate_path_loss_with_settings(
        settings,
        link.freq_mhz,
        link.tx_height_m,
        link.rx_height_m,
        link.step_m,
        &link.elevation_profile,
    )
}

#[cfg(test)]
mod coverage_generation_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    #[test]
    fn superseded_batch_does_no_work() {
        let current = AtomicU64::new(2);
        let calls = AtomicUsize::new(0);
        let result = CoverageGeneration {
            current: &current,
            version: 1,
        }
        .map(100, |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(1)
        });
        assert!(result.is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn superseded_batch_stops_between_paths_and_discards_partial_results() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let current = AtomicU64::new(1);
        let calls = AtomicUsize::new(0);
        let result = pool.install(|| {
            CoverageGeneration {
                current: &current,
                version: 1,
            }
            .map(100, |_| {
                if calls.fetch_add(1, Ordering::Relaxed) == 2 {
                    current.store(2, Ordering::Relaxed);
                }
                Some(1)
            })
        });
        assert!(result.is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn completed_batch_preserves_path_order_and_rejects_failed_paths() {
        let current = AtomicU64::new(1);
        let generation = CoverageGeneration {
            current: &current,
            version: 1,
        };
        assert_eq!(
            generation.map(5, |i| Some(i * i)),
            Some(vec![0, 1, 4, 9, 16])
        );
        assert_eq!(generation.map(5, |i| (i != 2).then_some(i)), None);
        assert_eq!(generation.map(0, Some), Some(vec![]));
    }
}
