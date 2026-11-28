//! Cache-only terrain lookups with at most one in-flight read per map consumer.
use crate::engine::terrain::{ElevationSample, ElevationSource, TerrainManager};
use eframe::egui;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const QUERY_INTERVAL: Duration = Duration::from_millis(80);

#[derive(Default)]
pub(crate) struct MapTerrainQueries {
    terrain: Option<TerrainManager>,
    pub(super) scale: Query<[f64; 4], Option<(f64, f64)>>,
    pub(super) details: Query<(f64, f64), ElevationSample>,
    pub(super) site: Query<(f64, f64, f64), Option<f64>>,
}

impl MapTerrainQueries {
    pub(super) fn bind(&mut self, terrain: &TerrainManager) {
        if self
            .terrain
            .as_ref()
            .is_none_or(|previous| !previous.same_instance(terrain))
        {
            *self = Self {
                terrain: Some(terrain.clone()),
                ..Default::default()
            };
        }
    }
}

type Key<K> = (u64, u64, K);

pub(super) struct Query<K, V> {
    ready: Option<(Key<K>, V)>,
    running: Option<(Key<K>, mpsc::Receiver<V>)>,
    last_start: Option<Instant>,
}

impl<K, V> Default for Query<K, V> {
    fn default() -> Self {
        Self {
            ready: None,
            running: None,
            last_start: None,
        }
    }
}

impl<K: Copy + PartialEq + Send + 'static, V: Copy + Send + 'static> Query<K, V> {
    pub(super) fn request(
        &mut self,
        terrain: &TerrainManager,
        ctx: &egui::Context,
        position: K,
        read: fn(&TerrainManager, K) -> V,
    ) -> Option<V> {
        if let Some((key, receiver)) = &self.running {
            match receiver.try_recv() {
                Ok(value) => {
                    self.ready = Some((*key, value));
                    self.running = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.running = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let key = (
            terrain.configuration_revision(),
            terrain.terrain_data_version(),
            position,
        );
        if let Some((saved, value)) = self.ready
            && saved == key
        {
            return Some(value);
        }
        if self.running.is_none() {
            let now = Instant::now();
            if let Some(start) = self.last_start
                && let Some(remaining) = QUERY_INTERVAL.checked_sub(now.duration_since(start))
                && !remaining.is_zero()
            {
                ctx.request_repaint_after(remaining);
                return None;
            }
            let (sender, receiver) = mpsc::channel();
            self.running = Some((key, receiver));
            self.last_start = Some(now);
            let terrain = terrain.clone();
            let repaint = ctx.clone();
            std::thread::spawn(move || {
                let _ = sender.send(read(&terrain, position));
                repaint.request_repaint();
            });
        }
        None
    }

    pub(super) fn previous(&self) -> Option<V> {
        self.ready.map(|(_, value)| value)
    }
}

pub(super) fn scale(
    terrain: &TerrainManager,
    [south, north, west, east]: [f64; 4],
) -> Option<(f64, f64)> {
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for row in 0..=10 {
        let lat = south + (north - south) * f64::from(row) / 10.0;
        for col in 0..=10 {
            let lon = west + (east - west) * f64::from(col) / 10.0;
            let sample = terrain.get_elevation_sample_cached_only(lat, lon);
            if sample.source != ElevationSource::Fallback && sample.elevation_m > -500.0 {
                low = low.min(sample.elevation_m);
                high = high.max(sample.elevation_m);
            }
        }
    }
    (low < high).then(|| ((low / 50.0).floor() * 50.0, (high / 50.0).ceil() * 50.0))
}

pub(super) fn details(terrain: &TerrainManager, (lat, lon): (f64, f64)) -> ElevationSample {
    terrain.get_elevation_sample_cached_only(lat, lon)
}

pub(super) fn site(terrain: &TerrainManager, (lat, lon, radius): (f64, f64, f64)) -> Option<f64> {
    let meters_per_lon_degree = 111_320.0 * lat.to_radians().cos().max(0.1);
    let mut samples = 0;
    let mut sum = 0.0;
    for vertex in 0..=6 {
        let (dy, dx) = if vertex == 6 {
            (0.0, 0.0)
        } else {
            (f64::from(vertex) * 60.0 - 30.0).to_radians().sin_cos()
        };
        let sample = terrain.get_elevation_sample_cached_only(
            lat + dy * radius / 111_320.0,
            lon + dx * radius / meters_per_lon_degree,
        );
        if sample.source != ElevationSource::Fallback && sample.elevation_m > -9999.0 {
            samples += 1;
            sum += sample.elevation_m;
        }
    }
    (samples > 0).then(|| sum / f64::from(samples))
}
