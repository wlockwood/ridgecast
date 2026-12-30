//! Solving every directed link in a network.
//!
//! An all-pairs recalculation is the operation behind "which of these sites can
//! actually talk to each other". It samples a terrain profile for every pair
//! that could plausibly close, composes clutter over it from land cover and any
//! measured LiDAR surface, and runs the configured propagation model across the
//! result.
//!
//! It lives at the crate root rather than in `app` because nothing about it is
//! interactive. The desktop application and a headless caller need identical
//! answers, and the cost of a run is dominated by terrain and LiDAR I/O that has
//! nothing to do with a user interface.
//!
//! # Shape of a run
//!
//! 1. Sample each receiver's noise floor once, and use it as that node's
//!    threshold for the rest of the run.
//! 2. Plan the LiDAR the whole run needs and fetch the shortfall in one phase, so
//!    a run's network cost is paid once against a total known in advance.
//! 3. Solve the pairs in bounded batches, publishing each batch as it lands.
//!
//! Progress arrives as [`CalcMessage`] values on the channel the caller supplies;
//! [`Wake`] is nudged whenever there is something new to look at.

use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::population::PopulationManager;
use crate::engine::terrain::TerrainManager;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::{CalcMessage, Wake};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

mod context;
mod lidar;
mod optimization;
mod profile;
mod proto_links;
mod publication;
mod reuse;
mod screening;
mod setup;
mod solve;

pub use reuse::SavedLinks;

use context::{PairPlan, RunContext};
pub(crate) use proto_links::ProtoLinkGate;
use publication::RecordingSender;
use screening::PairScreen;

/// Bounds the terrain profiles retained by an all-pairs link recalculation.
///
/// Radio Mobile networks can contain hundreds of units. Building every directed
/// pair before evaluating any of them makes memory grow quadratically and can
/// starve a renderer of even small staging-buffer allocations.
const LINK_RECALCULATION_BATCH_SIZE: usize = 128;

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod landcover_tests;
#[cfg(test)]
mod optimization_tests;
#[cfg(test)]
mod planning_tests;
#[cfg(test)]
mod proto_links_tests;
#[cfg(test)]
mod terrain_request_tests;
#[cfg(test)]
use profile::prepared_link_profile;

/// One all-pairs link recalculation, owning everything it needs.
///
/// Every field is owned or an `Arc`, so a run borrows nothing from its caller and
/// can be handed to a thread wholesale.
pub struct LinkSolve {
    /// Replaceable completed results; all cache operations run on this worker.
    pub cache: Option<Arc<crate::engine::link_cache::LinkCache>>,
    /// Resolved participants, already filtered to those that should take part.
    /// Their `rx_sensitivity_dbm` is replaced by the modelled noise floor during
    /// the run, which is what every link-budget gate downstream compares against.
    pub nodes: Vec<ResolvedNodeProfile>,
    /// When set, only pairs touching this node are solved.
    pub target: Option<NodeId>,
    pub frequency_mhz: f64,
    pub snr_marginal_db: f64,
    pub ambient_noise: AmbientNoiseConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub land_cover_config: LandCoverConfig,
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub population: Arc<PopulationManager>,
    /// Filled with a description of the LiDAR the run needs, for a caller that
    /// wants to show it while the run continues.
    pub lidar_storage: Arc<Mutex<Option<String>>>,
    /// Captured before sampling, not after: a tile that lands mid-pass may have
    /// reached some nodes and missed others, and recording the later revision
    /// would mark that mixed result as current.
    pub population_data_revision: usize,
    /// The status line shown while the model runs, which names the model.
    pub propagation_status: String,
    pub cancel: Option<Arc<AtomicBool>>,
    /// Links saved with the network being opened. A whole-network run reuses
    /// them when they were computed for exactly this run's inputs.
    pub saved_links: Option<SavedLinks>,
}

impl LinkSolve {
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Solves the network, publishing progress on `tx` until it finishes.
    ///
    /// Blocks for the whole run, so callers put it on a thread of its own. A
    /// caller that drops the receiver ends the run early, which is how
    /// cancellation works here.
    pub fn run(self, tx: Sender<CalcMessage>, wake: Wake) {
        self.run_inner(tx, wake, false)
    }

    /// A comparison needs every directional outcome including below-cutoff
    /// results. Reopen current source stores and bypass both saved and disk links.
    pub(crate) fn verify_pairs(mut self, tx: Sender<CalcMessage>) {
        self.saved_links = None;
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            self.run_inner(tx, Wake::noop(), true)
        })
    }

    fn run_inner(self, tx: Sender<CalcMessage>, wake: Wake, verify: bool) {
        // Destructured into the names the solve uses so it reads as one piece of
        // arithmetic rather than a long chain of field accesses.
        let Self {
            mut cache,
            nodes,
            target,
            frequency_mhz: global_freq,
            snr_marginal_db: snr_marginal,
            ambient_noise: ambient_noise_config,
            propagation,
            land_cover_config: lcc,
            terrain: tm,
            land_cover: lcm,
            population: pop_mgr,
            lidar_storage: link_lidar_storage,
            population_data_revision,
            propagation_status,
            cancel,
            saved_links,
        } = self;
        let (tm, _keep_decoded_terrain, lcm) = setup::fork_worker_stores(tm, lcm, &mut cache);
        if verify {
            if cache.is_none() {
                return;
            }
            cache = None;
        }
        let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let tx = RecordingSender::start(tx, nodes.len(), target, &propagation);
        let mut context = RunContext {
            tx,
            cache,
            nodes,
            target,
            global_freq,
            snr_marginal,
            ambient_noise_config,
            propagation,
            lcc,
            tm,
            lcm,
            pop_mgr,
            link_lidar_storage,
            population_data_revision,
            propagation_status,
            cancel,
            wake,
            noise_by_node: std::collections::HashMap::new(),
        };
        let _snapshot =
            crate::engine::propagation::enter_settings_snapshot(context.propagation.clone());

        let _download_trigger = crate::engine::download_tracker::set_download_trigger(
            crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
        );
        if !context.sample_noise_floors() {
            return;
        }

        let resume = context.resume_state(&saved_links);
        if !context.start_link_cache(&resume) {
            return;
        }
        let Some(total) = context.announce_pairs(&resume.link_inputs) else {
            return;
        };

        let initial_key = context.key_for_current_data();
        // A network opened with links saved for exactly these inputs skips
        // the solve, whatever has been downloaded elsewhere since.
        if context.reuse_existing_links(&resume, saved_links, initial_key, total) {
            return;
        }

        let mut proto_links = ProtoLinkGate::new(
            &context.tm,
            &context.lcm,
            &context.lcc,
            &context.propagation,
            context.global_freq,
            context.snr_marginal,
            &context.cancel,
        );
        let tx = &context.tx;
        tx.record()
            .set("proto_link_horizon_enabled", proto_links.enabled());
        tx.record().set("proto_link_horizon_mode", "budget_aware");
        tx.record().set("proto_links_pruned", 0);
        tx.record().set("bare_earth_pairs_reused", 0);

        let pairs = PairPlan {
            known: resume.known(),
            resume: &resume,
            screen: PairScreen::new(&context),
            total,
            initial_key,
        };
        let Some(surfaces) = context.plan_lidar_surfaces(&pairs, &mut proto_links) else {
            return;
        };
        context.solve_pairs(&pairs, &mut proto_links, surfaces);
    }
}
