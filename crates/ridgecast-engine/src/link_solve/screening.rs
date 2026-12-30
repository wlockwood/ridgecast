//! Cheap screening that decides which pairs need terrain at all.

use super::context::{PairPlan, RunContext};
use super::optimization;
use crate::engine::link_budget::{FREE_SPACE_GATE_MARGIN_DB, free_space_link_ceiling_db};
use std::sync::atomic::Ordering;

/// The free-space gate and the latitude index built from it.
pub(super) struct PairScreen {
    pub(super) gate: f64,
    pub(super) lat_index: Option<optimization::LatitudeFsplIndex>,
}

impl PairScreen {
    pub(super) fn new(context: &RunContext) -> Self {
        let nodes = &context.nodes;
        let propagation = &context.propagation;
        // The lowest carrier gives the widest optimistic search radius.
        let global_freq = nodes
            .iter()
            .map(|n| n.radio.mhz(context.global_freq))
            .fold(context.global_freq, f64::min);
        let gate = context.snr_marginal - FREE_SPACE_GATE_MARGIN_DB;
        let lat_index = propagation
            .supports_optimistic_fspl_gate()
            .then(|| optimization::LatitudeFsplIndex::build(nodes, global_freq, gate))
            .flatten();
        Self { gate, lat_index }
    }
}

impl RunContext {
    /// Indices of the nodes that take part in at least one pair the run still has to solve.
    pub(super) fn collect_needed_endpoints(&self, pairs: &PairPlan<'_>) -> Vec<usize> {
        let nodes = &self.nodes;
        let target = self.target;
        let global_freq = self.global_freq;
        let propagation = &self.propagation;
        let cancel = &self.cancel;
        let known = &pairs.known;
        let lat_index = pairs.screen.lat_index.as_ref();
        let gate = pairs.screen.gate;
        let fspl_enabled = propagation.supports_optimistic_fspl_gate();
        let mut needed = vec![false; nodes.len()];
        for (src_index, src) in nodes.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let scan_dst = |dst_index: usize, needed: &mut [bool]| {
                let dst = &nodes[dst_index];
                if src.id == dst.id
                    || !crate::engine::link_budget::node_types_can_link(src, dst)
                    || target.is_some_and(|id| src.id != id && dst.id != id)
                {
                    return;
                }
                let Some(global_freq) = src.radio.pair_mhz(dst.radio, global_freq) else {
                    return;
                };
                if known.get(src.id, dst.id).is_some() && known.get(dst.id, src.id).is_some() {
                    return;
                }
                let distance_m = crate::engine::terrain::haversine_distance_m(
                    src.lat, src.lon, dst.lat, dst.lon,
                );
                if fspl_enabled
                    && free_space_link_ceiling_db(src, dst, global_freq, distance_m) < gate
                    && free_space_link_ceiling_db(dst, src, global_freq, distance_m) < gate
                {
                    return;
                }
                needed[src_index] = true;
                needed[dst_index] = true;
            };
            if let Some(idx) = lat_index {
                for dst_index in idx.peers_in_lat_band(src_index) {
                    scan_dst(dst_index, &mut needed);
                }
            } else {
                for dst_index in (src_index + 1)..nodes.len() {
                    scan_dst(dst_index, &mut needed);
                }
            }
        }
        needed
            .into_iter()
            .enumerate()
            .filter_map(|(idx, flag)| flag.then_some(idx))
            .collect()
    }
}
