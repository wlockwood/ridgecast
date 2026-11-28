//! Bounded preparation of unordered paths; radio budgets remain directional.
use super::*;
use crate::engine::terrain::TerrainBatchRequest;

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
}

pub(super) struct ReverseClutter {
    pub clutter: Vec<f64>,
    pub classes: Vec<u8>,
}

impl PreparedPath {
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
