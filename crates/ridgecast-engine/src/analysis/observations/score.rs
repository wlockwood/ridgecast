//! Compare a frozen, reviewed recording with independent, cache-only
//! directional predictions. Always call on a worker.
mod delivery;
use super::{
    Measurement, Reception, SourceFormat,
    matching::{LocalStudy, MatchedStudy, ModelSnapshot},
};
use crate::{
    analysis::jobs::{AnalysisError, CancellationToken},
    engine::{
        ambient_noise,
        disk_cache::{self, CacheCategory},
        download_tracker::with_cached_downloads_only,
        landcover::LandCoverManager,
        path_budget::budget,
        population::PopulationManager,
        terrain::TerrainManager,
    },
    graph::models::{NodeId, ResolvedNodeProfile},
    headless::link::ReferenceLevel,
};
pub use delivery::Delivery;
pub(crate) use delivery::join as join_delivery;
use std::{collections::BTreeMap, fmt::Write, sync::Arc};

#[derive(Clone)]
pub struct FieldData {
    pub terrain: Arc<TerrainManager>,
    pub land: Arc<LandCoverManager>,
    pub population: Arc<PopulationManager>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct DataVersion {
    terrain: u64,
    config: u64,
    land: u64,
    land_content: u64,
    crops: u64,
    clear: u64,
    managers: [usize; 3],
    population: usize,
    surfaces: u64,
}

impl FieldData {
    pub fn version(&self) -> DataVersion {
        DataVersion {
            terrain: self.terrain.terrain_data_version(),
            config: self.terrain.configuration_revision(),
            land: self.land.worldcover_configuration_revision(),
            // Source publication changes predictions. Decoding unchanged
            // files into a cold cache must leave their evidence current.
            land_content: disk_cache::content_revision(CacheCategory::LandCover),
            crops: disk_cache::land_cover_crop_generation(),
            clear: disk_cache::clear_revision(CacheCategory::LandCover),
            managers: [
                Arc::as_ptr(&self.land) as usize,
                Arc::as_ptr(&self.terrain) as usize,
                Arc::as_ptr(&self.population) as usize,
            ],
            population: self.population.data_revision(),
            surfaces: crate::engine::itm_dsm::data_revision(),
        }
    }
}

pub struct FieldReport {
    /// Age cutoff for receiver noise overrides, identical across all paths and retries.
    pub evaluated_unix_seconds: u64,
    pub records: Arc<super::ObservationSet>,
    pub bindings: LocalStudy,
    pub model: ModelSnapshot,
    pub ambient: ambient_noise::AmbientNoiseConfig,
    pub data: Option<DataVersion>,
    pub delivery: Delivery,
    /// Source order, including unknown emitters and excluded observations.
    pub rows: Vec<FieldRow>,
    pub groups: Vec<(String, Summary)>,
}

#[derive(Debug)]
pub struct FieldRow {
    pub endpoints: Option<[NodeId; 2]>,
    pub measured_dbm: Option<f64>,
    pub measured_snr_db: Option<f64>,
    pub measurement: Measurement,
    pub prediction: Result<Arc<Prediction>, String>,
    pub rssi_error_db: Result<f64, &'static str>,
    pub predicted_snr_db: Option<f64>,
    pub snr_error_db: Result<f64, &'static str>,
}

#[derive(Debug)]
pub struct Prediction {
    pub positions: [(f64, f64); 2],
    pub frequency_mhz: f64,
    pub bandwidth_hz: f64,
    pub distance_m: f64,
    pub terrain: &'static str,
    pub elevation_sources: String,
    pub method: String,
    pub eirp_dbm: f64,
    pub calibration_db: f64,
    pub path_loss_db: f64,
    pub receive_gain_dbi: f64,
    pub receive_loss_db: f64,
    pub received_dbm: f64,
    pub modeled_floor_dbm: Option<f64>,
    pub effective_floor_dbm: Option<f64>,
    pub noise_source: &'static str,
}

#[derive(Debug)]
pub struct Summary {
    pub count: usize,
    pub bias_db: f64,
    pub median_db: f64,
    pub median_absolute_db: f64,
    pub mean_absolute_db: f64,
    pub p95_absolute_db: f64,
}

impl Summary {
    fn calculate(mut errors: Vec<f64>, cancel: &CancellationToken) -> Result<Self, AnalysisError> {
        let count = errors.len();
        let median = |values: &[f64]| values[(count - 1) / 2].midpoint(values[count / 2]);
        errors.sort_unstable_by(f64::total_cmp);
        let median_db = median(&errors);
        let (mut bias_db, mut mean_absolute_db) = (0., 0.);
        for error in &mut errors {
            cancel.check()?;
            bias_db += *error / count as f64;
            *error = error.abs();
            mean_absolute_db += *error / count as f64;
        }
        errors.sort_unstable_by(f64::total_cmp);
        Ok(Self {
            count,
            bias_db,
            median_db,
            median_absolute_db: median(&errors),
            mean_absolute_db,
            p95_absolute_db: errors[(95 * count).div_ceil(100) - 1],
        })
    }
}

type Position = (f64, f64);
type PathKey = ([NodeId; 2], [[u64; 2]; 2]);
type Cache = BTreeMap<PathKey, Result<Arc<Prediction>, String>>;
const MAX_PATHS: usize = 4096;
const POSITION_M: f64 = 50.;
const CLOCK_MS: f64 = 1000.;

#[derive(Clone, Copy)]
struct ScoringRun<'a> {
    input: &'a MatchedStudy,
    cancel: &'a CancellationToken,
    evaluated_unix_seconds: u64,
}

fn evaluate(
    run: ScoringRun<'_>,
    mut tx: ResolvedNodeProfile,
    mut rx: ResolvedNodeProfile,
    positions: [Position; 2],
    frequency: f64,
) -> Result<Arc<Prediction>, String> {
    let ScoringRun {
        input,
        cancel,
        evaluated_unix_seconds,
    } = run;
    let data = input.data.as_ref().ok_or("No terrain cache attached")?;
    (tx.lat, tx.lon) = positions[0];
    if positions[1] != (rx.lat, rx.lon) {
        // A measured override at the authored site does not move with a radio.
        rx.measured_noise_floors.clear();
    }
    (rx.lat, rx.lon) = positions[1];
    let evaluation = crate::link_eval::evaluate_link_profile_for_calibration(
        &tx,
        &rx,
        frequency,
        &data.terrain,
        &data.land,
        &input.model.land_cover,
        &input.model.propagation,
        cancel.flag(),
    )
    .map_err(|e| e.describe())?;
    // Same directional budget as headless links. A missing noise reference
    // must not destroy an independent power comparison.
    let forward = budget(
        &evaluation,
        &tx,
        &rx,
        rx.rx_sensitivity_dbm,
        ReferenceLevel::Sensitivity,
        evaluation.path_loss_db,
        false,
    );
    if !forward.received_level_dbm.is_finite() {
        return Err("Non-finite received level".into());
    }
    let heights = [tx.antenna_height_agl, rx.antenna_height_agl];
    let endpoints = [tx, rx];
    let geometry = crate::link_profile::analyze_profile_summary(
        crate::link_profile::ProfileDiagnosticsRequest {
            evaluation: &evaluation,
            endpoints: &endpoints,
            configured_heights_m: heights,
        },
        &|| cancel.is_canceled(),
    )?;
    let rx = &endpoints[1];
    let floor = ambient_noise::calculate_for_receiver_at(
        ambient_noise::ReceiverNoiseLocation {
            radio: rx,
            coordinate: positions[1],
        },
        frequency,
        &data.land,
        Some(&data.population),
        &input.network.config.ambient_noise,
        Some(evaluated_unix_seconds),
        &|| cancel.is_canceled(),
    );
    cancel.check().map_err(|e| e.to_string())?;
    let incomplete = matches!(
        floor.atmospheric,
        Some(crate::engine::atmospheric::AtmosphericStatus::Unavailable { .. })
    );
    Ok(Arc::new(Prediction {
        positions,
        frequency_mhz: frequency,
        bandwidth_hz: rx.noise_equivalent_bandwidth_hz,
        distance_m: evaluation.distance_m,
        terrain: match geometry.direct_ray_clear {
            Some(true) => "clear ray",
            Some(false) => "obstructed",
            None => "unknown ray",
        },
        elevation_sources: evaluation.terrain_source_summary,
        method: evaluation.provenance.badge(),
        eirp_dbm: forward.eirp_toward_far_end_dbm,
        calibration_db: forward.calibration_db,
        path_loss_db: forward.path_loss_db,
        receive_gain_dbi: forward.receive_gain_dbi,
        receive_loss_db: rx.system_loss_db,
        received_dbm: forward.received_level_dbm,
        modeled_floor_dbm: (!incomplete && floor.modeled_noise_floor_dbm.is_finite())
            .then_some(floor.modeled_noise_floor_dbm),
        effective_floor_dbm: floor.complete_noise_floor_dbm(),
        noise_source: floor.noise_floor_source.label(),
    }))
}

fn predict(
    run: ScoringRun<'_>,
    index: usize,
    endpoints: Option<[NodeId; 2]>,
    emitter: Option<Position>,
    cache: &mut Cache,
) -> Result<Arc<Prediction>, String> {
    let input = run.input;
    let row = &input.records.receptions[index];
    if row.conflicted {
        return Err("Conflicting directional observations".into());
    }
    let ids = endpoints.ok_or("Unmatched or excluded endpoints")?;
    let resolve = |id| input.network.resolve_node(id).ok_or("Unavailable radio");
    let tx = resolve(ids[0])?;
    let rx = resolve(ids[1])?;
    let frequency = tx
        .radio
        .pair_mhz(rx.radio, input.network.frequency_mhz)
        .filter(|v| v.is_finite() && *v > 0.)
        .ok_or("No shared modeling channel")?;
    let measured = row
        .measurement
        .frequency_mhz
        .ok_or("Unknown measurement frequency")?;
    if ((frequency * 1e6).round() - (measured * 1e6).round()).abs() > 1000. {
        return Err("Different measurement frequency".into());
    }
    let set = &input.records;
    let position = match set.manifest.format {
        SourceFormat::CsvV1 => input.receiver_position(index, POSITION_M, CLOCK_MS),
        SourceFormat::WaevV1 => set
            .station_positions
            .get(&row.receiver)
            .copied()
            .filter(|_| {
                set.manifest
                    .metadata
                    .position_accuracy_m
                    .is_some_and(|m| m <= POSITION_M)
            }),
    }
    .ok_or("Missing receiver position or excessive/unknown uncertainty")?;
    let positions = [emitter.unwrap_or((tx.lat, tx.lon)), position];
    let key = (
        ids,
        positions.map(|(lat, lon)| [lat.to_bits(), lon.to_bits()]),
    );
    if cache.len() >= MAX_PATHS && !cache.contains_key(&key) {
        return Err("4096 distinct path limit".into());
    }
    cache
        .entry(key)
        .or_insert_with(|| evaluate(run, tx, rx, positions, frequency))
        .clone()
}

fn residual(predicted: f64, measured: Option<f64>) -> Result<f64, &'static str> {
    let error = predicted - measured.ok_or("no measurement")?;
    error.is_finite().then_some(error).ok_or("invalid residual")
}

impl FieldRow {
    fn compare(
        rx: &Reception,
        endpoints: Option<[NodeId; 2]>,
        prediction: Result<Arc<Prediction>, String>,
    ) -> Self {
        let measurement = rx.measurement;
        let predicted = prediction.as_ref().map_err(|_| "no prediction");
        let rssi_error_db = predicted.and_then(|p| residual(p.received_dbm, rx.rssi_dbm));
        let snr = predicted.and_then(|p| {
            if !measurement.receiver_floor_reference {
                return Err("unverified SNR reference");
            }
            let bw = measurement.bandwidth_hz.ok_or("unknown bandwidth")?;
            if ((bw - p.bandwidth_hz) / p.bandwidth_hz).abs() > 0.005 {
                return Err("different bandwidth");
            }
            Ok(p.received_dbm - p.effective_floor_dbm.ok_or("unknown receiver floor")?)
        });
        Self {
            endpoints,
            measured_dbm: rx.rssi_dbm,
            measured_snr_db: rx.snr_db,
            measurement,
            prediction,
            rssi_error_db,
            predicted_snr_db: snr.ok(),
            snr_error_db: snr.and_then(|value| residual(value, rx.snr_db)),
        }
    }
}

pub fn score_observations(
    input: &MatchedStudy,
    cancel: &CancellationToken,
) -> Result<FieldReport, AnalysisError> {
    super::validation::prepare_comparison(input, cancel)?
        .publish(input.data.as_ref().map(FieldData::version))
}

pub(super) fn score_unpublished(
    input: &MatchedStudy,
    cancel: &CancellationToken,
) -> Result<FieldReport, AnalysisError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| {
            AnalysisError::InvalidInput("Unavailable system time for noise measurements.".into())
        })?;
    score_observations_at(input, cancel, now.as_secs())
}

fn score_observations_at(
    input: &MatchedStudy,
    cancel: &CancellationToken,
    evaluated_unix_seconds: u64,
) -> Result<FieldReport, AnalysisError> {
    cancel.check()?;
    input.validate_score_input(cancel)?;
    let run = ScoringRun {
        input,
        cancel,
        evaluated_unix_seconds,
    };
    // Loading cached files into previously empty slots can publish a new
    // terrain generation. Recompute once from scratch and only accept a
    // whole pass under a single stable generation.
    match score_once(run) {
        Err(AnalysisError::MissingData(_)) => score_once(run),
        result => result,
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static CHANGE_FIRST_PASS: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

fn score_once(run: ScoringRun<'_>) -> Result<FieldReport, AnalysisError> {
    let ScoringRun {
        input,
        cancel,
        evaluated_unix_seconds,
    } = run;
    cancel.check()?;
    let set = &input.records;
    if set.receptions.len() > super::MAX_ROWS * 2
        || set.transmissions.len() > super::MAX_ROWS
        || set.monitoring_windows.len() > super::MAX_ROWS
    {
        return Err(AnalysisError::InvalidInput(
            "Field recording exceeds row limits".into(),
        ));
    }
    let version = || input.data.as_ref().map(FieldData::version);
    let data = version();
    #[cfg(test)]
    if CHANGE_FIRST_PASS.replace(false) {
        input
            .data
            .as_ref()
            .unwrap()
            .population
            .update_sources(vec![]);
    }
    let delivery = delivery::join(set, cancel)?;
    let mut emitters = BTreeMap::new();
    for (tx, outcome) in set.transmissions.iter().zip(&delivery.attempts) {
        cancel.check()?;
        if let (Some(position), Ok(Some(index))) = (tx.event.position, outcome) {
            emitters.insert(*index, position);
        }
    }
    let mut cache = Cache::new();
    let mut rows = Vec::with_capacity(set.receptions.len());
    let mut groups = BTreeMap::<String, Vec<f64>>::new();
    let mut radios = BTreeMap::new();
    for (i, rx) in set.receptions.iter().enumerate() {
        cancel.check()?;
        let endpoints = rx
            .sender
            .as_deref()
            .and_then(|sender| Some([input.node_id(sender)?, input.node_id(&rx.receiver)?]));
        let prediction = with_cached_downloads_only(|| {
            predict(run, i, endpoints, emitters.get(&i).copied(), &mut cache)
        });
        let row = FieldRow::compare(rx, endpoints, prediction);
        if let (Some([sender, receiver]), Ok(p), Ok(error)) =
            (endpoints, &row.prediction, row.rssi_error_db)
        {
            let distance = if p.distance_m < 1000. {
                "under 1 km"
            } else if p.distance_m < 10000. {
                "1 to <10 km"
            } else {
                "10 km or more"
            };
            let site = |id| {
                input
                    .network
                    .get_node(id)
                    .and_then(|n| n.radio.site)
                    .map_or_else(|| format!("node #{id}"), |site| format!("site #{site}"))
            };
            let radio = input
                .network
                .get_node(receiver)
                .and_then(|n| {
                    n.attributes
                        .get("hardware")
                        .or(n.equipment_configuration_id.as_ref())
                })
                .or(set.manifest.metadata.hardware.as_ref());
            let next = radios.len() + 1;
            let radio = radio.map_or_else(
                || "unknown".into(),
                |id| {
                    format!(
                        "#{} {}",
                        radios.entry(id).or_insert(next),
                        id.chars().take(80).collect::<String>()
                    )
                },
            );
            for group in [
                "All".into(),
                format!("TX {}", site(sender)),
                format!("RX {}", site(receiver)),
                format!("Distance {distance}"),
                format!("Radio {radio}"),
                format!("Terrain {}", p.terrain),
            ] {
                groups.entry(group).or_default().push(error);
            }
        }
        rows.push(row);
    }
    let groups = groups
        .into_iter()
        .map(|(name, errors)| Ok((name, Summary::calculate(errors, cancel)?)))
        .collect::<Result<_, AnalysisError>>()?;
    cancel.check()?;
    if version() != data
        || data.is_some_and(|v| !v.land.is_multiple_of(2) || !v.config.is_multiple_of(2))
    {
        return Err(AnalysisError::MissingData(
            "Cached terrain or noise inputs changed. Run the comparison again.".into(),
        ));
    }
    Ok(FieldReport {
        evaluated_unix_seconds,
        records: set.clone(),
        bindings: input.approved().clone(),
        model: input.model.clone(),
        ambient: input.network.config.ambient_noise.clone(),
        data,
        delivery,
        rows,
        groups,
    })
}

fn number(v: Option<f64>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

impl FieldReport {
    /// Whitelist only numeric values, fixed outcome labels and fixed reason
    /// codes. Even local row numbers, station aliases and path names stay out.
    pub fn redacted_csv(&self, cancel: &CancellationToken) -> Result<String, AnalysisError> {
        let mut text = String::from(
            "schema,event,outcome,rssi_dbm,predicted_dbm,error_db,snr_db,predicted_snr_db,snr_error_db,observed_noise_dbm,modeled_noise_dbm,effective_noise_dbm,frequency_mhz,bandwidth_hz,snr_status\n",
        );
        for row in &self.rows {
            cancel.check()?;
            let p = row.prediction.as_ref().ok();
            let _ = writeln!(
                text,
                "1,reception,{},{},{},{},{},{},{},{},{},{},{},{},{}",
                row.rssi_error_db.err().unwrap_or("compared"),
                number(row.measured_dbm),
                number(p.map(|p| p.received_dbm)),
                number(row.rssi_error_db.ok()),
                number(row.measured_snr_db),
                number(row.predicted_snr_db),
                number(row.snr_error_db.ok()),
                number(row.measurement.noise_dbm),
                number(p.and_then(|p| p.modeled_floor_dbm)),
                number(p.and_then(|p| p.effective_floor_dbm)),
                number(row.measurement.frequency_mhz),
                number(row.measurement.bandwidth_hz),
                row.snr_error_db.err().unwrap_or("compared")
            );
        }
        for outcome in &self.delivery.attempts {
            cancel.check()?;
            let status = match outcome {
                Ok(Some(_)) => "delivered",
                Ok(None) => "miss",
                Err(reason) => reason,
            };
            let _ = writeln!(text, "1,attempt,{status},,,,,,,,,,,,");
        }
        cancel.check()?;
        Ok(text)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{ImportRequest, import_observations, matching::MatchedStudy};
    use crate::{analysis::jobs::CancellationToken, graph::routing::MeshNetwork};

    #[test]
    fn observation_delivery_denominator() {
        let cancel = CancellationToken::new();
        let mut csv = String::from(
            "event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end\nmonitoring,w,,b,c,,,2026-01-01T00:00:05Z,2026-01-01T00:00:45Z\n",
        );
        for i in 0..10 {
            let time = format!("2026-01-01T00:00:{:02}Z", 5 * i);
            csv += &format!("transmission,t{i},a,b,c,p{i},1,{time},\n");
            if (1..=6).contains(&i) {
                csv += &format!("reception,r{i},a,b,c,p{i},1,{time},\n");
            }
        }
        csv += "reception,r7,a,d,c,p7,1,2026-01-01T00:00:35Z,\n";
        csv += "reception,partial,a,b,c,,,2026-01-01T00:01:00Z,\n";
        let mut request = ImportRequest::csv(csv.as_bytes());
        request.metadata.clock_error_ms = Some(0.);
        let score = |receive_only| {
            let mut records = import_observations(&request, &cancel).unwrap().set;
            if receive_only {
                records.transmissions.clear();
            }
            let study = MatchedStudy::new(
                records.into(),
                MeshNetwork::new(),
                Default::default(),
                None,
                &cancel,
            )
            .unwrap();
            super::score_observations(&study, &cancel).unwrap()
        };
        let report = score(false);
        let (delivered, eligible) = (report.delivery.delivered, report.delivery.eligible);
        let receive_only_rate = score(true).delivery.rate();
        assert_eq!((delivered, eligible, receive_only_rate), (6, 8, None));
        assert_eq!(report.delivery.unmatched_receptions, 2);
        assert!(
            report
                .redacted_csv(&cancel)
                .unwrap()
                .lines()
                .all(|line| line.split(',').count() == 15)
        );
    }

    #[test]
    fn observation_partial_receptions_only_exclude_plausible_misses() {
        let cancel = CancellationToken::new();
        let mut request = ImportRequest::csv(
            concat!(
                "event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end\n",
                "monitoring,w,,b,c,,,2026-01-01T00:00:00Z,2026-01-01T00:00:45Z\n",
                "monitoring,w2,,d,c,,,2026-01-01T00:00:00Z,2026-01-01T00:00:45Z\n",
                "transmission,t1,a,b,c,p,1,2026-01-01T00:00:05Z,\n",
                "transmission,t2,a,b,c,p,2,2026-01-01T00:00:05Z,\n",
                "transmission,t3,a,d,c,p,1,2026-01-01T00:00:05Z,\n",
                "transmission,t4,a,b,c,q,1,2026-01-01T00:00:15Z,\n",
                "transmission,t5,a,b,c,r,1,2026-01-01T00:00:15Z,\n",
                "reception,r1,a,b,c,,1,2026-01-01T00:00:07.020Z,\n",
                "reception,r2,a,b,c,q,1,,\n",
                "reception,r3,x,b,c,,,2026-01-01T00:00:05Z,\n",
                "reception,r4,a,b,x,,,2026-01-01T00:00:05Z,\n",
                "reception,r5,a,b,c,,,2026-01-01T00:00:17.021Z,\n"
            )
            .as_bytes(),
        );
        request.metadata.clock_error_ms = Some(10.);
        let set = import_observations(&request, &cancel).unwrap().set;
        let result = super::delivery::join(&set, &cancel).unwrap();
        assert_eq!(
            result
                .attempts
                .iter()
                .map(Result::is_err)
                .collect::<Vec<_>>(),
            [true, false, false, true, false]
        );
        assert_eq!(
            (
                result.delivered,
                result.eligible,
                result.unmatched_receptions
            ),
            (0, 3, 5)
        );
    }

    pub(in super::super) fn cached_data()
    -> (tempfile::TempDir, super::FieldData, super::ModelSnapshot) {
        use crate::engine::{
            population::PopulationManager,
            terrain::{TerrainManager, TerrainManagerConfig},
        };
        let (scratch, mut inputs, _, land) = crate::link_eval::preparation_tests::fixture();
        let path = scratch.path().join("terrain/3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.; 4])
            .unwrap();
        drop(encoder);
        let terrain = TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let data = super::FieldData {
            terrain: terrain.into(),
            land,
            population: PopulationManager::with_sources(Some(scratch.path().join("pop")), vec![])
                .into(),
        };
        inputs.land_cover.enabled = false;
        let model = super::ModelSnapshot {
            land_cover: inputs.land_cover,
            propagation: inputs.propagation,
        };
        (scratch, data, model)
    }

    #[test]
    fn observation_cached_directional_power_and_private_csv() {
        use crate::graph::models::NodeProfile;
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, data, model) = cached_data();
        let cancel = CancellationToken::new();
        let mut request=ImportRequest::csv(concat!(
            "event,event_id,sender,receiver,lat_deg,lon_deg,rssi_dbm,snr_db,noise_dbm,frequency_mhz,bandwidth_hz,snr_reference\n",
            "reception,e1,hidden1,hidden2,43.5,-78.45,-100,10,-110,915,125000,receiver_floor\n",
            "reception,e2,hidden1,hidden2,43.5,-78.45,-99,10,,915,125000,\n",
            "reception,e3,hidden1,hidden2,43.5,-78.45,-99,10,,915,62500,receiver_floor\n",
            "reception,e4,hidden1,hidden2,43.5,-78.45,-99,10,,916,,\n",
            "reception,e5,hidden1,hidden2,,,,-1,,,,\n",
            "reception,e6,hidden3,hidden2,43.5,-78.45,-100,10,-110,915,125000,receiver_floor\n"
        ).as_bytes());
        request.metadata.position_accuracy_m = Some(7.);
        request.metadata.clock_error_ms = Some(10.);
        let set = import_observations(&request, &cancel).unwrap().set;
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 915.;
        mesh.config.ambient_noise.maximum_measurement_age_seconds = 100;
        for (id, lon, power) in [(1, -78.5, 12.), (2, -78.45, 26.), (3, -78.5, 12.)] {
            let mut node = NodeProfile {
                id,
                lat: 43.5,
                lon,
                tx_power_dbm: Some(power),
                noise_equivalent_bandwidth_hz: Some(125000.),
                ..Default::default()
            };
            node.attributes
                .insert("field_id".into(), format!("hidden{id}"));
            if id == 2 {
                node.equipment_configuration_id = Some("synthetic".into());
                node.measured_noise_floors
                    .push(super::ambient_noise::MeasuredNoiseFloor {
                        value_dbm: -91.,
                        center_frequency_hz: Some(915_000_000.),
                        frequency_range_hz: None,
                        noise_equivalent_bandwidth_hz: 125000.,
                        statistic: Default::default(),
                        measured_at: 100,
                        duration_seconds: 10.,
                        equipment_configuration_id: "synthetic".into(),
                        broadband_white_noise: false,
                        notes: String::new(),
                    });
            }
            mesh.add_node(node);
        }
        let mut study = MatchedStudy::new(set.into(), mesh, model, None, &cancel).unwrap();
        study.data = Some(data);
        // Different emitter IDs force two independent evaluations. The first
        // run, including any cold-cache retry, is exactly on the age cutoff.
        let mut report = super::score_observations_at(&study, &cancel, 200).unwrap();
        assert_eq!(report.evaluated_unix_seconds, 200);
        let expired = super::score_observations_at(&study, &cancel, 201).unwrap();
        assert_eq!(expired.evaluated_unix_seconds, 201);
        for i in [0, 5] {
            let current = report.rows[i].prediction.as_ref().unwrap();
            let later = expired.rows[i].prediction.as_ref().unwrap();
            assert_eq!(current.effective_floor_dbm, Some(-91.));
            assert_ne!(later.effective_floor_dbm, Some(-91.));
            assert_eq!(later.effective_floor_dbm, later.modeled_floor_dbm);
        }
        let first = &report.rows[0];
        let p = first.prediction.as_ref().unwrap();
        assert_eq!(p.positions, [(43.5, -78.5), (43.5, -78.45)]);
        assert_eq!(first.rssi_error_db, Ok(p.received_dbm + 100.));
        assert_eq!(
            first.snr_error_db,
            Ok(p.received_dbm - p.effective_floor_dbm.unwrap() - 10.)
        );
        assert!(report.rows[1].snr_error_db.is_err() && report.rows[2].snr_error_db.is_err());
        assert!(report.rows[3].rssi_error_db.is_err() && report.rows[4].prediction.is_err());
        assert_eq!(report.groups[0].1.count, 4);
        let csv = report.redacted_csv(&cancel).unwrap();
        assert!(!csv.contains("hidden") && !csv.contains("-78.45") && !csv.contains("e1,"));
        assert!(csv.lines().all(|line| line.split(',').count() == 15));
        let before = p.received_dbm;
        let mut transmitter = study.network.get_node(1).unwrap().clone();
        transmitter.tx_power_dbm = Some(17.);
        study.network.add_node(transmitter);
        assert!(super::score_observations(&study, &cancel).is_err());
        let mut changed = MatchedStudy::new(
            study.records.clone(),
            study.network,
            study.model,
            None,
            &cancel,
        )
        .unwrap();
        changed.data = study.data;
        report = super::score_observations(&changed, &cancel).unwrap();
        assert!(
            (report.rows[0].prediction.as_ref().unwrap().received_dbm - before - 5.).abs() < 1e-8
        );
        cancel.cancel();
        assert!(report.redacted_csv(&cancel).is_err());
        assert!(super::score_observations(&changed, &cancel).is_err());
    }

    #[test]
    fn observation_uncertain_clock_and_duplicate_attempts_are_unknown() {
        let cancel = CancellationToken::new();
        let mut request = ImportRequest::csv(
            concat!(
                "event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end\n",
                "monitoring,w,,b,c,,,2026-01-01T00:00:05Z,2026-01-01T00:00:45Z\n",
                "transmission,t1,a,b,c,p1,1,2026-01-01T00:00:05Z,\n",
                "transmission,t2,a,b,c,p2,1,2026-01-01T00:00:20Z,\n",
                "transmission,t3,a,b,c,p2,1,2026-01-01T00:00:21Z,\n",
                "transmission,t4,a,b,c,p4,1,2026-01-01T00:00:30Z,\n",
                "reception,r4,a,b,c,p4,1,2026-01-01T00:00:32Z,\n",
                "transmission,t5,a,b,c,p5,1,2026-01-01T00:00:42.999Z,\n",
                "transmission,t6,a,b,x,p6,1,2026-01-01T00:00:37Z,\n",
                "transmission,t7,a,b,c,p7,1,2026-01-01T00:00:35Z,\n",
                "reception,r7,a,b,c,p7,1,2026-01-01T00:00:36Z,\n"
            )
            .as_bytes(),
        );
        for (clock, rate) in [(None, None), (Some(10.), Some(1.))] {
            request.metadata.clock_error_ms = clock;
            let set = import_observations(&request, &cancel).unwrap().set;
            let result = super::delivery::join(&set, &cancel).unwrap();
            assert!(result.attempts[..6].iter().all(Result::is_err));
            assert_eq!(result.rate(), rate);
        }
    }

    #[test]
    fn observation_same_send_distinct_listeners_and_attempts() {
        let cancel = CancellationToken::new();
        let mut request = ImportRequest::csv(
            concat!(
                "event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end\n",
                "monitoring,w,,b,c,,,2026-01-01T00:00:00Z,2026-01-01T00:00:45Z\n",
                "monitoring,v,,d,c,,,2026-01-01T00:00:00Z,2026-01-01T00:00:45Z\n",
                "transmission,t1,a,b,c,p,1,2026-01-01T00:00:05Z,\n",
                "transmission,t2,a,d,c,p,1,2026-01-01T00:00:05Z,\n",
                "reception,r1,a,b,c,p,1,2026-01-01T00:00:06Z,\n",
                "reception,r2,a,d,c,p,1,2026-01-01T00:00:06Z,\n",
                "transmission,t3,a,b,c,p,2,2026-01-01T00:00:06Z,\n",
                "transmission,t4,a,d,c,p,1,2026-01-01T00:00:35Z,\n",
                "reception,r3,d,a,c,p,2,2026-01-01T00:00:06Z,\n",
            )
            .as_bytes(),
        );
        request.metadata.clock_error_ms = Some(0.);
        let set = import_observations(&request, &cancel).unwrap().set;
        let result = super::delivery::join(&set, &cancel).unwrap();
        assert_eq!(
            result.attempts,
            [Ok(Some(0)), Ok(Some(1)), Ok(None), Ok(None)]
        );
        assert_eq!(result.unmatched_receptions, 1);
    }

    #[test]
    fn observation_bias_positive_means_overprediction() {
        assert_eq!(super::residual(-95., Some(-100.)), Ok(5.));
        let summary =
            super::Summary::calculate(vec![-1., -5., 3., 7.], &CancellationToken::new()).unwrap();
        assert_eq!(
            (
                summary.bias_db,
                summary.median_db,
                summary.median_absolute_db,
                summary.mean_absolute_db,
                summary.p95_absolute_db
            ),
            (1., 1., 4., 4., 7.)
        );
    }
}
