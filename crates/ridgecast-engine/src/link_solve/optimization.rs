//! Bounded preparation of unordered paths; radio budgets remain directional.
use super::*;
use crate::engine::parallel::LinkProfile;
use crate::engine::terrain::TerrainBatchRequest;
use rayon::prelude::*;
use std::sync::atomic::Ordering;

/// Every iterator partition retains its terrain handles across profiles. Only
/// one bounded chunk of paths is resident, regardless of the network size.
pub(super) fn map_profile_pairs<T: Send>(
    pairs: &[(usize, usize)],
    terrain: &TerrainManager,
    cancel: &AtomicBool,
    evaluate: impl Fn(&mut Option<TerrainBatchRequest>, usize, usize) -> T + Sync + Send,
) -> Option<Vec<T>> {
    let active = || !cancel.load(Ordering::Relaxed);
    let policy = crate::engine::download_tracker::current_download_policy();
    let task_cancel = crate::engine::download_tracker::current_task_cancellation();
    if !active() {
        return None;
    }
    let values = if crate::engine::terrain::is_main_thread() {
        let mut session = terrain.profile_session(&active).ok();
        pairs
            .iter()
            .map(|&(a, b)| active().then(|| evaluate(&mut session, a, b)))
            .collect::<Option<Vec<_>>>()
    } else {
        pairs
            .par_iter()
            .with_min_len(4)
            .map_init(
                || terrain.profile_session(&active).ok(),
                |session, &(a, b)| {
                    active().then(|| {
                        let mut run = || {
                            crate::engine::download_tracker::with_download_policy(policy, || {
                                evaluate(session, a, b)
                            })
                        };
                        if let Some(flag) = &task_cancel {
                            crate::engine::download_tracker::with_task_cancellation(
                                flag.clone(),
                                run,
                            )
                        } else {
                            run()
                        }
                    })
                },
            )
            .collect::<Option<Vec<_>>>()
    };
    active().then_some(values).flatten()
}

pub(super) struct PreparedPath {
    pub terrain: Vec<f64>,
    pub clutter: Vec<f64>,
    pub classes: Vec<u8>,
    pub complete: bool,
    pub reverse: Option<ReverseClutter>,
    pub coarse: crate::engine::itm_dsm::CoarseObstructionUse,
}

pub(super) struct ReverseClutter {
    pub clutter: Vec<f64>,
    pub classes: Vec<u8>,
    pub coarse: crate::engine::itm_dsm::CoarseObstructionUse,
}

impl PreparedPath {
    pub(super) fn directional_coarse(
        &self,
        reverse: bool,
    ) -> crate::engine::itm_dsm::CoarseObstructionUse {
        if reverse {
            self.reverse
                .as_ref()
                .map_or(self.coarse, |result| result.coarse)
        } else {
            self.coarse
        }
    }
    pub(super) fn directional_classes(&self, reverse: bool) -> std::borrow::Cow<'_, [u8]> {
        if !reverse {
            std::borrow::Cow::Borrowed(&self.classes)
        } else if let Some(context) = &self.reverse {
            std::borrow::Cow::Borrowed(&context.classes)
        } else {
            std::borrow::Cow::Owned(self.classes.iter().copied().rev().collect())
        }
    }

    /// Reverses samples, never budgets or the model's terminal roles. Each
    /// direction is evaluated independently even when the path is reciprocal.
    pub(super) fn direction(
        &self,
        src: &ResolvedNodeProfile,
        dst: &ResolvedNodeProfile,
        frequency_mhz: f64,
        step_m: f64,
        reverse: bool,
    ) -> LinkProfile {
        let mut terrain = self.terrain.clone();
        let mut clutter = self.clutter.clone();
        let classes = self.directional_classes(reverse);
        if reverse {
            terrain.reverse();
            if let Some(context) = &self.reverse {
                clutter.clone_from(&context.clutter);
            } else {
                clutter.reverse();
            }
        }
        let tx_clutter = clutter.first().copied().unwrap_or(0.0);
        let rx_clutter = clutter.last().copied().unwrap_or(0.0);
        LinkProfile {
            id: 0,
            freq_mhz: frequency_mhz,
            tx_height_m: src.height_agl_over(tx_clutter),
            rx_height_m: dst.height_agl_over(rx_clutter),
            tx_height_agl_m: src.height_agl_over(tx_clutter),
            rx_height_agl_m: dst.height_agl_over(rx_clutter),
            step_m,
            elevation_profile: terrain,
            clutter_profile: Some(clutter),
            tx_clutter_m: tx_clutter,
            rx_clutter_m: rx_clutter,
            tx_class: classes.first().copied().unwrap_or(0),
            rx_class: classes.last().copied().unwrap_or(0),
            endpoints: Some([(src.lat, src.lon), (dst.lat, dst.lon)]),
        }
    }
}

/// Conservative latitude-band pre-filter for the optimistic free-space link gate.
///
/// Sorts participating nodes by latitude so `peers_in_lat_band` and `out_of_lat_band`
/// can reject distant pairs in $O(1)$ arithmetic (without trig) whenever their
/// latitude separation alone exceeds their maximum possible free-space range.
pub(super) struct LatitudeFsplIndex {
    lats: Vec<f64>,
    max_lat_delta_deg: Vec<f64>,
    lat_order: Vec<(f64, usize)>,
}

impl LatitudeFsplIndex {
    /// Minimum great-circle meters per degree of latitude on a 6,371 km sphere
    /// is `111,194.9 m`; `110,000.0` is strictly conservative.
    const CONSERVATIVE_M_PER_LAT_DEG: f64 = 110_000.0;

    pub(super) fn build(
        nodes: &[ResolvedNodeProfile],
        freq_mhz: f64,
        gate_db: f64,
    ) -> Option<Self> {
        if nodes.is_empty()
            || !freq_mhz.is_finite()
            || freq_mhz <= 0.0
            || !gate_db.is_finite()
            || nodes.iter().any(|n| !n.lat.is_finite())
        {
            return None;
        }
        let mut max_eirp = f64::NEG_INFINITY;
        let mut max_rx_term = f64::NEG_INFINITY;
        let mut eirps = Vec::with_capacity(nodes.len());
        let mut rx_terms = Vec::with_capacity(nodes.len());
        for node in nodes {
            let eirp = node.prediction_dbm();
            let rx_term = node.antenna_gain_dbi - node.system_loss_db - node.rx_sensitivity_dbm;
            if !eirp.is_finite() || !rx_term.is_finite() {
                return None;
            }
            max_eirp = max_eirp.max(eirp);
            max_rx_term = max_rx_term.max(rx_term);
            eirps.push(eirp);
            rx_terms.push(rx_term);
        }
        let freq_term = 20.0 * freq_mhz.log10() + 32.44;
        let mut lats = Vec::with_capacity(nodes.len());
        let mut max_lat_delta_deg = Vec::with_capacity(nodes.len());
        let mut lat_order = Vec::with_capacity(nodes.len());
        for (idx, node) in nodes.iter().enumerate() {
            let best_budget_1km =
                (eirps[idx] + max_rx_term).max(max_eirp + rx_terms[idx]) - freq_term;
            let headroom = best_budget_1km - gate_db;
            // `free_space_snr_db` clamps distance at 1 m (-60 dB relative to 1 km).
            let delta = if headroom < -60.0 {
                -1.0
            } else {
                let max_range_m = 1_000.0 * 10.0_f64.powf((headroom / 20.0).min(8.0));
                max_range_m / Self::CONSERVATIVE_M_PER_LAT_DEG + 1e-9
            };
            lats.push(node.lat);
            max_lat_delta_deg.push(delta);
            lat_order.push((node.lat, idx));
        }
        lat_order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Some(Self {
            lats,
            max_lat_delta_deg,
            lat_order,
        })
    }

    #[inline]
    pub(super) fn out_of_lat_band(&self, a: usize, b: usize) -> bool {
        let limit = self.max_lat_delta_deg[a].min(self.max_lat_delta_deg[b]);
        (self.lats[a] - self.lats[b]).abs() > limit
    }

    pub(super) fn peers_in_lat_band(&self, src_index: usize) -> Vec<usize> {
        let delta = self.max_lat_delta_deg[src_index];
        if delta < 0.0 {
            return Vec::new();
        }
        let lat = self.lats[src_index];
        let lo = lat - delta;
        let hi = lat + delta;
        let start = self.lat_order.partition_point(|&(l, _)| l < lo);
        let end = self.lat_order.partition_point(|&(l, _)| l <= hi);
        let mut peers: Vec<usize> = self.lat_order[start..end]
            .iter()
            .filter_map(|&(_, dst_index)| {
                (dst_index > src_index && !self.out_of_lat_band(src_index, dst_index))
                    .then_some(dst_index)
            })
            .collect();
        peers.sort_unstable();
        peers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::parallel::calculate_links_parallel_with_settings;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn pair_preparation_runs_once_per_pair_and_retains_input_order() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().to_path_buf()),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let calls = AtomicUsize::new(0);
        let cancel = AtomicBool::new(false);
        let pairs = vec![(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3)];
        let result = map_profile_pairs(&pairs, &terrain, &cancel, |_, a, b| {
            calls.fetch_add(1, Ordering::Relaxed);
            (a, b)
        });
        assert_eq!(result, Some(pairs));
        assert_eq!(calls.load(Ordering::Relaxed), 6);
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            map_profile_pairs(&[(0, 1)], &terrain, &cancel, |_, _, _| 1),
            None
        );
        assert_eq!(calls.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn reverse_profile_swaps_terminal_context_and_preserves_asymmetric_models() {
        use crate::engine::propagation::{PropagationModel, PropagationSettings};
        let mut a = crate::graph::models::NodeProfile::default().resolve(None);
        a.antenna_height_agl = 80.0;
        a.lat = 47.5;
        a.lon = -122.5;
        let mut b = a.clone();
        b.antenna_height_agl = 2.0;
        b.lon += 0.03;
        let path = PreparedPath {
            terrain: vec![100.0, 104.0, 115.0, 102.0],
            clutter: vec![1.0, 4.0, 7.0, 2.0],
            classes: vec![21, 41, 42, 22],
            complete: true,
            reverse: None,
            coarse: Default::default(),
        };
        let forward = path.direction(&a, &b, 915.0, 100.0, false);
        let reverse = path.direction(&b, &a, 915.0, 100.0, true);
        assert_eq!(reverse.elevation_profile, vec![102.0, 115.0, 104.0, 100.0]);
        assert_eq!(reverse.tx_class, forward.rx_class);
        assert_eq!(reverse.rx_class, forward.tx_class);
        assert_eq!(reverse.tx_height_m, forward.rx_height_m);
        assert_eq!(reverse.endpoints, Some([(b.lat, b.lon), (a.lat, a.lon)]));
        for model in [
            PropagationModel::ItmLongleyRice,
            PropagationModel::ItuRP1812,
            PropagationModel::ItuRP1812Complete,
        ] {
            let settings = PropagationSettings {
                model,
                ..Default::default()
            };
            let mut explicit = path.terrain.clone();
            explicit.reverse();
            let expected = crate::engine::propagation::calculate_path_loss_with_settings(
                &settings,
                915.0,
                reverse.tx_height_m,
                reverse.rx_height_m,
                100.0,
                &explicit,
            );
            if model != PropagationModel::ItuRP1812Complete && model != PropagationModel::ItuRP1812
            {
                let actual = calculate_links_parallel_with_settings(
                    &[reverse_profile(&path, &a, &b)],
                    &settings,
                );
                assert_eq!(
                    actual[0].path_loss_db.to_bits(),
                    expected.path_loss_db.to_bits(),
                    "{model:?}"
                );
            }
        }
    }

    fn reverse_profile(
        path: &PreparedPath,
        a: &ResolvedNodeProfile,
        b: &ResolvedNodeProfile,
    ) -> LinkProfile {
        path.direction(b, a, 915.0, 100.0, true)
    }

    #[test]
    fn latitude_fspl_index_never_prunes_any_pair_clearing_fspl_gate() {
        let specs = [
            (-68.0, -179.5, 47.0, 12.0, -125.0),
            (-67.95, 179.5, 10.0, 0.0, -90.0),
            (-12.5, -45.0, 30.0, 6.0, -110.0),
            (0.0, 0.0, -20.0, 0.0, -60.0),
            (0.0, 0.000001, -20.0, 0.0, -60.0),
            (47.6, -122.3, 36.0, 8.0, -118.0),
            (47.62, -122.3, 14.0, 2.0, -100.0),
            (69.5, 19.0, 46.0, 10.0, -122.0),
        ];
        let nodes: Vec<_> = specs
            .iter()
            .enumerate()
            .map(|(i, &(lat, lon, tx, gain, sens))| {
                let mut n = crate::graph::models::NodeProfile::default().resolve(None);
                n.id = (i + 1) as u32;
                n.lat = lat;
                n.lon = lon;
                n.tx_power_dbm = tx;
                n.antenna_gain_dbi = gain;
                n.system_loss_db = 0.0;
                n.rx_sensitivity_dbm = sens;
                n
            })
            .collect();

        for &freq in &[50.0, 915.0, 5800.0] {
            for &cutoff in &[-20.0, 0.0, 15.0] {
                let gate = cutoff - crate::engine::link_budget::FREE_SPACE_GATE_MARGIN_DB;
                let index = LatitudeFsplIndex::build(&nodes, freq, gate).unwrap();
                for i in 0..nodes.len() {
                    let peers = index.peers_in_lat_band(i);
                    for j in (i + 1)..nodes.len() {
                        let dist_m = crate::engine::terrain::haversine_distance_m(
                            nodes[i].lat,
                            nodes[i].lon,
                            nodes[j].lat,
                            nodes[j].lon,
                        );
                        let clears_fspl = crate::engine::link_budget::free_space_link_ceiling_db(
                            &nodes[i], &nodes[j], freq, dist_m,
                        ) >= gate
                            || crate::engine::link_budget::free_space_link_ceiling_db(
                                &nodes[j], &nodes[i], freq, dist_m,
                            ) >= gate;
                        if clears_fspl {
                            assert!(
                                !index.out_of_lat_band(i, j),
                                "false FSPL lat prune for ({i}, {j}) freq={freq} cutoff={cutoff}"
                            );
                            assert!(
                                peers.contains(&j),
                                "peers_in_lat_band missed ({i}, {j}) freq={freq} cutoff={cutoff}"
                            );
                        }
                    }
                }
            }
        }
    }
}
