//! Comparison of logged positions against cached RF model predictions.
mod input;
pub use input::{Mapping, Observation, Table};
use std::sync::atomic::{AtomicBool, Ordering};

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Field comparison canceled.".into())
    } else {
        Ok(())
    }
}
use crate::{
    engine::{
        landcover::{LandCoverConfig, LandCoverManager},
        path_budget::{ReferenceLevel, budget},
        propagation::PropagationSettings,
        terrain::TerrainManager,
    },
    graph::{
        models::{CalibrationDb, NodeType, ResolvedNodeProfile},
        routing::MeshNetwork,
    },
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Metric {
    Rssi,
    Snr,
}

impl Metric {
    pub fn unit(self) -> &'static str {
        match self {
            Self::Rssi => "RSSI (dBm)",
            Self::Snr => "SNR (dB)",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Request {
    pub mapping: Mapping,
    pub metric: Metric,
    pub fallback_source: Option<u32>,
    /// SNR and sensitivity margin are different. A fixed receiver noise
    /// floor is explicit and keeps this comparison independent of downloads.
    pub noise_floor_dbm: f64,
}

pub struct Sources<'a> {
    pub mesh: &'a MeshNetwork,
    pub receiver: ResolvedNodeProfile,
    pub terrain: &'a TerrainManager,
    pub land: &'a LandCoverManager,
    pub clutter: &'a LandCoverConfig,
    pub propagation: &'a PropagationSettings,
}

pub struct Sample {
    pub source: u32,
    pub lat: f64,
    pub lon: f64,
    pub timestamp: Option<String>,
    pub observed: f64,
    pub predicted: f64,
}

impl Sample {
    pub fn residual_db(&self) -> f64 {
        self.observed - self.predicted
    }
}

/// Population scatter around the mean residual, computed online to avoid
/// loss of precision for nearly constant differences.
#[derive(Default, Debug)]
pub struct Stats {
    pub count: usize,
    pub bias_db: f64,
    centered_sum: f64,
    squared_sum: f64,
}
impl Stats {
    fn add(&mut self, delta: f64) {
        self.count += 1;
        let prior = self.bias_db;
        self.bias_db += (delta - prior) / self.count as f64;
        self.centered_sum += (delta - prior) * (delta - self.bias_db);
        self.squared_sum += delta * delta;
    }
    pub fn scatter_db(&self) -> f64 {
        (self.centered_sum.max(0.) / self.count.max(1) as f64).sqrt()
    }
    pub fn rmse_db(&self) -> f64 {
        (self.squared_sum / self.count.max(1) as f64).sqrt()
    }
}

pub struct Proposal {
    pub id: String,
    pub name: String,
    pub previous: Option<CalibrationDb>,
    pub stats: Stats,
}
impl Proposal {
    /// Residuals use the current prediction, so add the correction only once.
    pub fn proposed(&self) -> Result<CalibrationDb, &'static str> {
        CalibrationDb::try_from(self.previous.map_or(0., CalibrationDb::value) + self.stats.bias_db)
    }
}

pub struct Comparison {
    pub samples: Vec<Sample>,
    pub excluded: BTreeMap<String, usize>,
    pub stats: Stats,
    pub systems: Vec<Proposal>,
    pub request: Request,
    pub bins: [usize; 41],
}

impl Comparison {
    /// Bound map and plot work independently of the statistical sample size.
    pub fn preview(&self) -> impl Iterator<Item = &Sample> {
        self.samples
            .iter()
            .step_by(self.samples.len().div_ceil(1500).max(1))
    }

    fn new(request: Request) -> Self {
        Self {
            samples: Vec::new(),
            excluded: BTreeMap::new(),
            systems: Vec::new(),
            stats: Stats::default(),
            request,
            bins: [0; 41],
        }
    }
    fn exclude(&mut self, reason: impl Into<String>) {
        *self.excluded.entry(reason.into()).or_default() += 1;
    }
    fn record(&mut self, sample: Sample, system: Option<&mut Proposal>) {
        let delta = sample.residual_db();
        if !delta.is_finite() || delta.abs() > 1000. {
            self.exclude("Invalid prediction");
            return;
        }
        let bin = delta.round().clamp(-20., 20.) as i32 + 20;
        self.bins[bin as usize] += 1;
        self.stats.add(delta);
        if let Some(group) = system {
            group.stats.add(delta);
        }
        self.samples.push(sample);
    }
}

impl Sources<'_> {
    pub fn analyze(
        &self,
        table: &Table,
        request: Request,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Comparison, String> {
        let metrics = match request.metric {
            Metric::Rssi => request.mapping.rssi,
            Metric::Snr => request.mapping.snr,
        };
        if metrics.is_none() {
            return Err("Map a column for the selected comparison.".into());
        }
        if request.metric == Metric::Snr && !(-250.0..=0.).contains(&request.noise_floor_dbm) {
            return Err("Check the receiver noise floor.".into());
        }
        if !(self.mesh.frequency_mhz.is_finite() && self.mesh.frequency_mhz > 0.) {
            return Err("Invalid network frequency.".into());
        }
        let observations = table.observations(request.mapping, cancel)?;
        let _settings =
            crate::engine::propagation::enter_settings_snapshot(self.propagation.clone());
        let mut receiver = self.receiver.clone();
        let mut report = Comparison::new(request);
        let mut systems = BTreeMap::new();
        // Repeated GPS fixes (stops and packet bursts) use the same immutable radio,
        // noise level and model for this comparison. Never memoize missing data.
        let mut predictions =
            lru::LruCache::new(const { std::num::NonZeroUsize::new(1024).unwrap() });
        for observation in observations {
            check(cancel)?;
            let Some(observed) = (match request.metric {
                Metric::Rssi => observation.rssi_dbm,
                Metric::Snr => observation.snr_db,
            }) else {
                report.exclude("No value for selected metric");
                continue;
            };
            let Some(id) = observation.source.or(request.fallback_source) else {
                report.exclude("Missing source ID and no single selected site");
                continue;
            };
            let Some(node) = self
                .mesh
                .get_node(id)
                .filter(|n| n.enabled && n.node_type != NodeType::Marker)
            else {
                report.exclude("Unknown, disabled or marker source");
                continue;
            };
            receiver.lat = observation.lat;
            receiver.lon = observation.lon;
            let key = (id, receiver.lat.to_bits(), receiver.lon.to_bits());
            let predicted = if let Some(&cached) = predictions.get(&key) {
                cached
            } else {
                let Some(tx) = self.mesh.resolve_node(id) else {
                    report.exclude("Unavailable transmitter");
                    continue;
                };
                if !(0.0..=500_000.).contains(&crate::engine::terrain::haversine_distance_m(
                    tx.lat,
                    tx.lon,
                    receiver.lat,
                    receiver.lon,
                )) {
                    report.exclude("Invalid path or over 500 km");
                    continue;
                }
                let evaluation = match crate::link_eval::evaluate_link_profile_for_calibration(
                    &tx,
                    &receiver,
                    self.mesh.frequency_mhz,
                    self.terrain,
                    self.land,
                    self.clutter,
                    self.propagation,
                    cancel,
                ) {
                    Ok(path) => path,
                    Err(gap) => {
                        check(cancel)?;
                        report.exclude(gap.describe());
                        continue;
                    }
                };
                let signal = budget(
                    &evaluation,
                    &tx,
                    &receiver,
                    request.noise_floor_dbm,
                    ReferenceLevel::NoiseFloor,
                    evaluation.path_loss_db,
                    false,
                );
                let predicted = match request.metric {
                    Metric::Rssi => signal.received_level_dbm,
                    Metric::Snr => signal.fade_margin_db,
                };
                if predicted.is_finite() {
                    predictions.put(key, predicted);
                }
                predicted
            };
            let group = if let Some((key, system)) = node
                .system_id
                .as_deref()
                .and_then(|key| self.mesh.get_system(key).map(|s| (key, s)))
            {
                Some(systems.entry(key).or_insert_with(|| Proposal {
                    id: key.to_owned(),
                    name: system.name.clone(),
                    previous: system.calibration,
                    stats: Stats::default(),
                }))
            } else {
                None
            };
            report.record(
                Sample {
                    source: id,
                    lat: receiver.lat,
                    lon: receiver.lon,
                    timestamp: observation.timestamp,
                    observed,
                    predicted,
                },
                group,
            );
        }
        check(cancel)?;
        report.systems = systems
            .into_values()
            .filter(|p| p.stats.count > 0)
            .collect();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_field_fit_models_snr_and_applies_correction_exactly_once() {
        field_fixture(false)
    }

    #[test]
    fn planning_bench_drive_log() {
        field_fixture(true)
    }

    fn field_fixture(batch: bool) {
        use crate::graph::models::{NodeProfile, SystemProfile};
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (scratch, input, _, land) = crate::link_eval::preparation_tests::fixture();
        let path = scratch.path().join("terrain/3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[110.; 4])
            .unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_gedtm30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.;
        mesh.systems_mut()
            .insert("radio".into(), SystemProfile::default());
        mesh.add_node(NodeProfile {
            id: 7,
            lat: 43.5,
            lon: -78.5,
            system_id: Some("radio".into()),
            enabled: true,
            ..Default::default()
        });
        let file = scratch.path().join("drive.csv");
        std::fs::write(
            &file,
            if batch {
                let rows = (0..128)
                    .map(|i| format!("{},-78.45,-85,15,7\n", 43.51 + f64::from(i % 16) * 0.0001))
                    .collect::<String>();
                format!("lat,lon,rssi,snr,source\n{rows}")
            } else {
                "lat,lon,rssi,snr,source\n43.51,-78.45,-85,15,\n43.52,-78.45,-82,18,555\n"
                    .to_owned()
            },
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let table = Table::load(&file, &cancel).unwrap();
        let run = |mesh: &MeshNetwork, metric| {
            Sources {
                mesh,
                receiver: input.target.clone(),
                terrain: &terrain,
                land: &land,
                clutter: &input.land_cover,
                propagation: &input.propagation,
            }
            .analyze(
                &table,
                Request {
                    mapping: Mapping::guess(&table),
                    metric,
                    fallback_source: Some(7),
                    noise_floor_dbm: -100.,
                },
                &cancel,
            )
            .unwrap()
        };
        if batch {
            let report =
                crate::performance::planning_probe("drive_128", 2, || run(&mesh, Metric::Rssi));
            assert_eq!(report.stats.count, 128);
            return;
        }
        let rssi = run(&mesh, Metric::Rssi);
        assert_eq!(rssi.stats.count, 1, "{:?}", rssi.excluded);
        assert_eq!(rssi.excluded.values().sum::<usize>(), 1);
        assert_eq!(rssi.systems[0].id, "radio");
        let snr = run(&mesh, Metric::Snr);
        assert!((rssi.stats.bias_db - snr.stats.bias_db).abs() < 1e-6);
        let power = mesh.resolve_node(7).unwrap().eirp();
        mesh.systems_mut().get_mut("radio").unwrap().calibration = Some(4f64.try_into().unwrap());
        let corrected = run(&mesh, Metric::Rssi);
        assert_eq!(power, mesh.resolve_node(7).unwrap().eirp());
        assert!((rssi.stats.bias_db - corrected.stats.bias_db - 4.).abs() < 1e-6);
    }
    #[test]
    fn diagnostics_have_observed_minus_predicted_sign_and_keep_prior_correction() {
        let mut report = Comparison::new(Request {
            metric: Metric::Rssi,
            mapping: Mapping::default(),
            fallback_source: None,
            noise_floor_dbm: -120.,
        });
        let mut group = Proposal {
            id: "a".into(),
            name: "A".into(),
            previous: Some(3.0.try_into().unwrap()),
            stats: Stats::default(),
        };
        for observed in [-82., -76.] {
            report.record(
                Sample {
                    source: 7,
                    lat: 1.,
                    lon: 1.,
                    timestamp: None,
                    observed,
                    predicted: -80.,
                },
                Some(&mut group),
            );
        }
        assert_eq!(report.stats.bias_db, 1.);
        assert_eq!(report.stats.scatter_db(), 3.);
        assert_eq!(report.stats.rmse_db(), 10f64.sqrt());
        assert_eq!(group.proposed().unwrap().value(), 4.);
        assert_eq!(report.bins[18], 1);
        assert_eq!(report.bins[24], 1);
    }
}
