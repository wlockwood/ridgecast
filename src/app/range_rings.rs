//! Geographic caching and single-pass classification for node range rings (PA13).
//!
//! Range rings for selected nodes are computed in true geographic coordinates
//! and cached across camera pans/zooms. Point classification is performed once
//! per ring segment endpoint rather than twice.

use crate::graph::models::NodeId;

/// One ring's inputs. Coordinates and range are `f64` bit patterns so the key
/// compares exactly and stays `Eq`; `range_bits` is metres.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct RangeRingNodeKey {
    pub id: NodeId,
    pub lat_bits: u64,
    pub lon_bits: u64,
    pub range_bits: u64,
    pub label: String,
}

/// Number of complete intervals before the map's rendering budget is applied.
pub(crate) fn range_circle_count(spacing_m: f64, limit_m: f64) -> u64 {
    if !spacing_m.is_finite() || !limit_m.is_finite() || spacing_m <= 0.0 || limit_m <= 0.0 {
        return 0;
    }
    let intervals = ((limit_m + 0.001) / spacing_m).floor();
    if intervals >= u64::MAX as f64 {
        0
    } else {
        intervals as u64
    }
}

/// Everything the ring geometry depends on; the cache is rebuilt only when this changes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct RangeRingGeomKey {
    pub default_range_bits: u64,
    pub nodes: Vec<RangeRingNodeKey>,
}

/// A range ring in geographic coordinates (independent of camera). `outer_chains`
/// are the arcs outside every other selected node's range (drawn solid);
/// `faint_chains` are the arcs inside another ring (drawn faint). Points are `(lat, lon)`.
#[derive(Clone, Debug)]
pub(crate) struct GeographicRing {
    pub label: String,
    pub id: NodeId,
    pub node_lat: f64,
    pub node_lon: f64,
    pub range_m: f64,
    pub points: Vec<(f64, f64)>, // 256 geodesic points (lat, lon)
    pub outer_chains: Vec<Vec<(f64, f64)>>,
    pub faint_chains: Vec<Vec<(f64, f64)>>,
}

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

/// Only one in-flight computation per layer. A pan can reuse geographic points.
/// Editing a site cancels obsolete work before another worker can start.
struct Pending {
    key: Arc<RangeRingGeomKey>,
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Vec<GeographicRing>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct RangeRingCache {
    geom_key: Option<Arc<RangeRingGeomKey>>,
    cached_rings: Vec<GeographicRing>,
    pending: Option<Pending>,
}

impl RangeRingCache {
    pub(crate) fn frame(
        &mut self,
        ctx: &egui::Context,
        key: RangeRingGeomKey,
        classify: bool,
    ) -> &[GeographicRing] {
        if let Some(job) = &self.pending {
            if *job.key != key {
                job.cancel.store(true, Ordering::Relaxed);
            }
            match job.result.try_recv() {
                Ok(rings) => {
                    if !job.cancel.load(Ordering::Relaxed) {
                        self.geom_key = Some(job.key.clone());
                        self.cached_rings = rings;
                    }
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.geom_key.as_deref() == Some(&key) {
            return &self.cached_rings;
        }
        if self.pending.is_none() && !key.nodes.is_empty() {
            let key = Arc::new(key);
            let cancel = Arc::new(AtomicBool::new(false));
            let (send, result) = mpsc::sync_channel(1);
            let job = Pending {
                key: key.clone(),
                cancel: cancel.clone(),
                result,
            };
            let ctx = ctx.clone();
            if std::thread::Builder::new()
                .name("map-rings".into())
                .spawn(move || {
                    let rings = Self::compute(&key, classify, &cancel);
                    let _ = send.send(rings);
                    ctx.request_repaint();
                })
                .is_ok()
            {
                self.pending = Some(job);
            }
        }
        &[]
    }

    #[cfg(test)]
    fn get_or_update(&mut self, key: RangeRingGeomKey) -> &[GeographicRing] {
        if self.geom_key.as_deref() != Some(&key) {
            self.cached_rings = Self::compute(&key, true, &AtomicBool::new(false));
            self.geom_key = Some(Arc::new(key));
        }
        &self.cached_rings
    }

    fn compute(key: &RangeRingGeomKey, classify: bool, cancel: &AtomicBool) -> Vec<GeographicRing> {
        const RING_SEGMENTS: usize = 256;

        let mut rings: Vec<GeographicRing> = Vec::with_capacity(key.nodes.len());
        for node in &key.nodes {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let lat = f64::from_bits(node.lat_bits);
            let lon = f64::from_bits(node.lon_bits);
            let range_m = f64::from_bits(node.range_bits);
            if !range_m.is_finite() || range_m <= 0.0 {
                continue;
            }

            let mut points = Vec::with_capacity(RING_SEGMENTS);
            for i in 0..RING_SEGMENTS {
                let theta = (i as f64) / (RING_SEGMENTS as f64) * std::f64::consts::TAU;
                let (pt_lat, pt_lon) =
                    crate::engine::terrain::geodesic_destination(lat, lon, theta, range_m);
                points.push((pt_lat, pt_lon));
            }

            rings.push(GeographicRing {
                label: node.label.clone(),
                id: node.id,
                node_lat: lat,
                node_lon: lon,
                range_m,
                points,
                outer_chains: Vec::new(),
                faint_chains: Vec::new(),
            });
        }

        if !classify {
            return rings;
        }
        for idx in 0..rings.len() {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            // Both distance and destination use the same 6371 km sphere. By
            // the triangle inequality, separated circles cannot hide any arc.
            // Include near-tangencies so roundoff cannot change classification.
            let origin = &rings[idx];
            let neighbors: Vec<_> = rings
                .iter()
                .enumerate()
                .filter(|(j, other)| {
                    *j != idx
                        && crate::engine::terrain::haversine_distance_m(
                            origin.node_lat,
                            origin.node_lon,
                            other.node_lat,
                            other.node_lon,
                        ) <= origin.range_m + other.range_m + 0.01
                })
                .map(|(_, other)| other)
                .collect();
            let is_outside_others = |lat, lon| {
                neighbors.iter().all(|other| {
                    crate::engine::terrain::haversine_distance_m(
                        lat,
                        lon,
                        other.node_lat,
                        other.node_lon,
                    ) >= other.range_m
                })
            };
            let n = rings[idx].points.len();
            if n < 3 {
                continue;
            }

            // PA13: Classify each endpoint once into a slice rather than evaluating twice per segment.
            let is_outside: Vec<bool> = (0..n)
                .map(|i| is_outside_others(rings[idx].points[i].0, rings[idx].points[i].1))
                .collect();

            type RingSubsegment = ((f64, f64), (f64, f64), bool);
            let mut subsegments: Vec<RingSubsegment> = Vec::with_capacity(n + 8);
            for i in 0..n {
                let next_i = (i + 1) % n;
                let (p0_lat, p0_lon) = rings[idx].points[i];
                let (p1_lat, p1_lon) = rings[idx].points[next_i];
                let out0 = is_outside[i];
                let out1 = is_outside[next_i];

                if out0 == out1 {
                    subsegments.push(((p0_lat, p0_lon), (p1_lat, p1_lon), out0));
                } else {
                    let theta0 = (i as f64) / (n as f64) * std::f64::consts::TAU;
                    let mut theta1 = ((i + 1) as f64) / (n as f64) * std::f64::consts::TAU;
                    if theta1 < theta0 {
                        theta1 += std::f64::consts::TAU;
                    }

                    // Bisect the segment to locate where it crosses another ring's edge.
                    let mut t_low = 0.0;
                    let mut t_high = 1.0;
                    for _ in 0..8 {
                        let t_mid = 0.5 * (t_low + t_high);
                        let th = theta0 + t_mid * (theta1 - theta0);
                        let (mid_lat, mid_lon) = crate::engine::terrain::geodesic_destination(
                            rings[idx].node_lat,
                            rings[idx].node_lon,
                            th,
                            rings[idx].range_m,
                        );
                        if is_outside_others(mid_lat, mid_lon) == out0 {
                            t_low = t_mid;
                        } else {
                            t_high = t_mid;
                        }
                    }
                    let t_cross = 0.5 * (t_low + t_high);
                    let th_cross = theta0 + t_cross * (theta1 - theta0);
                    let (cross_lat, cross_lon) = crate::engine::terrain::geodesic_destination(
                        rings[idx].node_lat,
                        rings[idx].node_lon,
                        th_cross,
                        rings[idx].range_m,
                    );

                    subsegments.push(((p0_lat, p0_lon), (cross_lat, cross_lon), out0));
                    subsegments.push(((cross_lat, cross_lon), (p1_lat, p1_lon), out1));
                }
            }

            // Group contiguous subsegments into polylines for crisp, joined rendering.
            let mut outer_chains: Vec<Vec<(f64, f64)>> = Vec::new();
            let mut faint_chains: Vec<Vec<(f64, f64)>> = Vec::new();
            let mut current_chain: Vec<(f64, f64)> = Vec::new();
            let mut current_is_outer: Option<bool> = None;

            for (start, end, is_outer) in subsegments {
                if current_is_outer == Some(is_outer) {
                    current_chain.push(end);
                } else {
                    if let Some(outer) = current_is_outer
                        && current_chain.len() >= 2
                    {
                        if outer {
                            outer_chains.push(current_chain);
                        } else {
                            faint_chains.push(current_chain);
                        }
                    }
                    current_is_outer = Some(is_outer);
                    current_chain = vec![start, end];
                }
            }
            if let Some(outer) = current_is_outer
                && current_chain.len() >= 2
            {
                if outer {
                    outer_chains.push(current_chain);
                } else {
                    faint_chains.push(current_chain);
                }
            }

            // The ring is closed, so a chain running through index 0 was split in two;
            // rejoin first and last if they meet there (same for faint chains below).
            rejoin_closed_chains(&mut outer_chains);
            rejoin_closed_chains(&mut faint_chains);

            rings[idx].outer_chains = outer_chains;
            rings[idx].faint_chains = faint_chains;
        }

        rings
    }
}

/// Joins the last chain onto the first when they meet at the ring's start/end point.
///
/// A ring is closed, so a run of one class that crosses index 0 is emitted as a last chain
/// and a first chain. With a single chain there is nothing to join: it already starts and
/// ends at index 0, so it is left as one closed polyline rather than being merged into itself.
fn rejoin_closed_chains(chains: &mut Vec<Vec<(f64, f64)>>) {
    if chains.len() < 2 {
        return;
    }
    let (Some(first_pt), Some(last_pt)) = (
        chains.first().and_then(|chain| chain.first()).copied(),
        chains.last().and_then(|chain| chain.last()).copied(),
    ) else {
        return;
    };
    let dlat = first_pt.0 - last_pt.0;
    let dlon = first_pt.1 - last_pt.1;
    if dlat * dlat + dlon * dlon < 1e-12
        && let Some(mut merged) = chains.pop()
    {
        merged.extend(chains[0].iter().skip(1).copied());
        chains[0] = merged;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superseded_worker_never_paints_an_old_center() {
        let ctx = egui::Context::default();
        let mut cache = RangeRingCache::default();
        let key = |lat: f64| RangeRingGeomKey {
            default_range_bits: 0,
            nodes: vec![RangeRingNodeKey {
                id: 1,
                lat_bits: lat.to_bits(),
                lon_bits: 0,
                range_bits: 1000f64.to_bits(),
                label: String::new(),
            }],
        };
        assert!(RangeRingCache::compute(&key(2.), true, &AtomicBool::new(true)).is_empty());
        assert!(cache.frame(&ctx, key(1.), true).is_empty());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rings = cache.frame(&ctx, key(2.), true);
            if !rings.is_empty() {
                assert_eq!(rings[0].node_lat, 2.);
                assert_eq!(rings[0].outer_chains.len(), 1);
                assert!(rings[0].faint_chains.is_empty());
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    #[test]
    fn rejoin_merges_wrapped_chain_and_leaves_single_chain_closed() {
        let mut wrapped = vec![
            vec![(0.0, 0.0), (0.0, 1.0)],
            vec![(0.0, 1.0), (1.0, 1.0)],
            vec![(1.0, 1.0), (0.0, 0.0)],
        ];
        rejoin_closed_chains(&mut wrapped);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(
            wrapped[0],
            vec![(1.0, 1.0), (0.0, 0.0), (0.0, 1.0)],
            "last chain is prepended to the first without duplicating the shared point"
        );

        let closed = vec![(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (0.0, 0.0)];
        let mut single = vec![closed.clone()];
        rejoin_closed_chains(&mut single);
        assert_eq!(single, vec![closed]);

        let mut apart = vec![vec![(0.0, 0.0), (0.0, 1.0)], vec![(2.0, 2.0), (3.0, 3.0)]];
        rejoin_closed_chains(&mut apart);
        assert_eq!(apart.len(), 2);
    }

    #[test]
    fn single_point_classification_and_cache_reuse() {
        let mut cache = RangeRingCache::default();
        let key1 = RangeRingGeomKey {
            default_range_bits: 5000.0_f64.to_bits(),
            nodes: vec![
                RangeRingNodeKey {
                    id: 1,
                    lat_bits: 47.6062_f64.to_bits(),
                    lon_bits: (-122.3321_f64).to_bits(),
                    range_bits: 5000.0_f64.to_bits(),
                    label: "Node 1".into(),
                },
                RangeRingNodeKey {
                    id: 2,
                    lat_bits: 47.6162_f64.to_bits(),
                    lon_bits: (-122.3221_f64).to_bits(),
                    range_bits: 5000.0_f64.to_bits(),
                    label: "Node 2".into(),
                },
            ],
        };

        let rings1 = cache.get_or_update(key1.clone());
        assert_eq!(rings1.len(), 2);
        assert_eq!(rings1[0].points.len(), 256);
        assert!(!rings1[0].outer_chains.is_empty());
        assert!(!rings1[0].faint_chains.is_empty());

        let ptr1 = rings1.as_ptr();

        // Second call with same key must return identical cached slice
        let rings2 = cache.get_or_update(key1);
        let ptr2 = rings2.as_ptr();
        assert_eq!(
            ptr1, ptr2,
            "cache must reuse already computed geographic geometry"
        );
    }
}
