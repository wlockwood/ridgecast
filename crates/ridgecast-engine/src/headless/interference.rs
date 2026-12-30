//! Cancellable link-level named co-channel interference scenarios.
use super::{
    Engine,
    link::{
        LinkEvaluationSettings, LinkReport, ReferenceLevel, evaluate_link_with_settings_cancellable,
    },
};
use crate::{
    analysis::jobs::CancellationToken,
    engine::{
        ambient_noise::{AmbientNoiseConfig, NoiseFloorMode},
        interference::{BackgroundPolicy, CoChannelScenario, ScenarioReport, evaluate_scenario},
    },
    graph::models::ResolvedNodeProfile,
};

/// A desired link plus the named co-channel interferers to score against it.
#[derive(Clone, Debug)]
pub struct ScenarioRequest {
    pub desired_transmitter: ResolvedNodeProfile,
    pub receiver: ResolvedNodeProfile,
    pub frequency_mhz: f64,
    pub ambient_noise: AmbientNoiseConfig,
    pub settings: LinkEvaluationSettings,
    pub scenario: CoChannelScenario,
}
#[derive(serde::Serialize)]
pub struct LinkScenarioReport {
    pub desired_transmitter: ResolvedNodeProfile,
    pub receiver: ResolvedNodeProfile,
    pub ambient_noise: AmbientNoiseConfig,
    pub land_cover: crate::engine::landcover::LandCoverConfig,
    pub terrain_data_revision: u64,
    pub land_cover_data_revision: usize,
    /// A strict two-way noise-floor report, when both receiver references are
    /// available. One-way SINR requires only the actual scenario receiver floor.
    pub legacy_link: Option<LinkReport>,
    pub legacy_link_unavailable_reason: Option<String>,
    pub scenario: ScenarioReport,
    pub authored_scenario: CoChannelScenario,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub frequency_mhz: f64,
}
/// Evaluates the desired link and each interferer's received power at the scenario receiver,
/// then combines them into SINR. Worker threads only: every path is a terrain-backed link
/// evaluation. Returns `Err` on cancellation, unavailable terrain on any path, or an
/// unavailable receiver background.
pub fn run(
    engine: &Engine,
    request: &ScenarioRequest,
    cancel: &CancellationToken,
) -> Result<LinkScenarioReport, String> {
    cancel.check().map_err(|e| e.to_string())?;
    request.scenario.validate()?;
    let frequency_mhz = request
        .desired_transmitter
        .radio
        .pair_mhz(request.receiver.radio, request.frequency_mhz)
        .ok_or("The desired pair has no off-site channel.")?;
    let _settings =
        crate::engine::propagation::enter_settings_snapshot(request.settings.propagation.clone());
    let evaluate = |source: &ResolvedNodeProfile,
                    receiver: &ResolvedNodeProfile,
                    config: &AmbientNoiseConfig,
                    reference: ReferenceLevel|
     -> Result<LinkReport, String> {
        if !source.radio.follow_peer
            && source.radio.hz(request.frequency_mhz) != (frequency_mhz * 1e6).round() as u64
        {
            return Err(format!(
                "Radio #{} is not co-channel with the desired transmitter.",
                source.id
            ));
        }
        let report = evaluate_link_with_settings_cancellable(
            engine,
            source,
            receiver,
            frequency_mhz,
            reference,
            config,
            &request.settings,
            &|| cancel.check().is_err(),
        )?;
        cancel.check().map_err(|e| e.to_string())?;
        // A path predicted over fallback or unknown elevation is not a measurement of the
        // scenario; refuse it rather than score interference from flat-earth guesses.
        if report.elevation_sources.contains("Fallback") || report.elevation_sources == "Unknown" {
            return Err("terrain unavailable for scenario path".into());
        }
        Ok(report)
    };
    let legacy_attempt = evaluate(
        &request.desired_transmitter,
        &request.receiver,
        &request.ambient_noise,
        ReferenceLevel::NoiseFloor,
    );
    let (
        legacy,
        legacy_link_unavailable_reason,
        desired_signal_dbm,
        selected_floor_dbm,
        legacy_snr_db,
    ) = match legacy_attempt {
        Ok(report) => {
            let signal = report.forward.received_level_dbm;
            let floor = report.forward.reference_level_dbm;
            let snr = report.forward.fade_margin_db;
            (Some(report), None, signal, floor, snr)
        }
        Err(reason) => {
            // A missing reverse receiver floor must not invalidate a known
            // forward desired RF path. This fallback still performs the
            // same physical propagation and rejects unavailable terrain.
            let physical = evaluate(
                &request.desired_transmitter,
                &request.receiver,
                &request.ambient_noise,
                ReferenceLevel::Sensitivity,
            )?;
            let noise = crate::engine::ambient_noise::calculate_for_node(
                &request.receiver,
                frequency_mhz,
                engine.land_cover(),
                Some(engine.population()),
                &request.ambient_noise,
                None,
                0,
            );
            let floor = noise.complete_noise_floor_dbm().ok_or_else(||
                    "Requested atmospheric noise is unavailable at the actual scenario receiver; a complete receiver background is required".to_string())?;
            cancel.check().map_err(|error| error.to_string())?;
            let signal = physical.forward.received_level_dbm;
            (None, Some(reason), signal, floor, signal - floor)
        }
    };
    // ModeledWithoutOccupancy recomputes the background from the model alone, dropping measured
    // floors and shared-band occupancy, which would otherwise count the interferers' own
    // energy twice. Other policies use the floor already selected for the desired link.
    let mut config = request.ambient_noise.clone();
    let mut receiver = request.receiver.clone();
    let background =
        if request.scenario.background_policy == BackgroundPolicy::ModeledWithoutOccupancy {
            config.shared_band_occupancy_enabled = false;
            receiver.noise_floor_mode = NoiseFloorMode::ModeledOnly;
            receiver.measured_noise_floors.clear();
            crate::engine::ambient_noise::calculate_for_node(
                &receiver,
                frequency_mhz,
                engine.land_cover(),
                Some(engine.population()),
                &config,
                None,
                0,
            )
            .complete_noise_floor_dbm()
            .ok_or_else(|| {
                "Requested atmospheric background is unavailable for this scenario".to_string()
            })?
        } else {
            selected_floor_dbm
        };
    let mut scenario = evaluate_scenario(
        desired_signal_dbm,
        background,
        &request.scenario,
        cancel,
        |source| {
            cancel.check().map_err(|e| e.to_string())?;
            // Interfering RF power does not depend on a noise floor at that
            // transmitter's unused reverse receiver. The background is selected
            // once above at the actual scenario receiver.
            evaluate(source, &receiver, &config, ReferenceLevel::Sensitivity)
                .map(|report| report.forward.received_level_dbm)
        },
    )?;
    scenario.legacy_snr_db = legacy_snr_db;
    Ok(LinkScenarioReport {
        desired_transmitter: request.desired_transmitter.clone(),
        receiver: request.receiver.clone(),
        ambient_noise: request.ambient_noise.clone(),
        land_cover: request.settings.land_cover.clone(),
        terrain_data_revision: engine.terrain().terrain_data_version(),
        land_cover_data_revision: engine.land_cover().data_revision(),
        legacy_link: legacy,
        legacy_link_unavailable_reason,
        scenario,
        authored_scenario: request.scenario.clone(),
        propagation: request.settings.propagation.clone(),
        frequency_mhz,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::{engine::TestEngine, link::evaluate_link_with_settings};

    #[test]
    fn known_interfering_power_does_not_require_its_reverse_receiver_noise() {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let engine = TestEngine::new();
        let terrain_path = engine
            .terrain()
            .cache_dir()
            .join("glo30/Copernicus_DSM_COG_10_N00_00_E000_00_DEM.tif");
        std::fs::create_dir_all(terrain_path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(terrain_path).unwrap()).unwrap();
        encoder
            .new_image::<Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0; 4])
            .unwrap();
        drop(encoder);
        let mut terrain = engine.terrain().config();
        terrain.enable_3dep = false;
        terrain.enable_3dep_s3_mirror = false;
        terrain.enable_glo30 = true;
        terrain.enable_legacy_skadi_fallback = false;
        engine.terrain().update_config(terrain);
        let measured_radio = |id, lat, lon| {
            let mut radio = crate::graph::models::NodeProfile {
                id,
                lat,
                lon,
                ..Default::default()
            }
            .resolve(None);
            radio.measured_noise_floors.push(serde_json::from_value(serde_json::json!({
                "center_frequency_hz":915000000.0,"noise_equivalent_bandwidth_hz":radio.noise_equivalent_bandwidth_hz,
                "equipment_configuration_id":radio.equipment_configuration_id,"value_dbm":-92.0})).unwrap());
            radio
        };
        let receiver = measured_radio(1, 0.30, 0.30);
        let source = crate::graph::models::NodeProfile {
            id: 2,
            lat: 0.32,
            lon: 0.32,
            ..Default::default()
        }
        .resolve(None);
        let ambient = AmbientNoiseConfig {
            atmospheric: Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
            ..Default::default()
        };
        let settings = LinkEvaluationSettings {
            propagation: crate::engine::propagation::PropagationSettings {
                itm_dsm: crate::engine::propagation::ItmDsmSettings {
                    land_cover_blobs: false,
                    ..Default::default()
                },
                ..Default::default()
            },
            land_cover: crate::engine::landcover::LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
        };
        // The contribution transmitter has no compatible measured floor and
        // 915 MHz is outside the requested atmospheric component's contract.
        // Its reverse noise report is unavailable, although forward RF is known.
        assert!(
            evaluate_link_with_settings(
                &engine,
                &source,
                &receiver,
                915.0,
                ReferenceLevel::NoiseFloor,
                &ambient,
                &settings
            )
            .unwrap_err()
            .contains("atmospheric")
        );
        let physical = evaluate_link_with_settings(
            &engine,
            &source,
            &receiver,
            915.0,
            ReferenceLevel::Sensitivity,
            &ambient,
            &settings,
        )
        .unwrap();
        assert!(
            physical.elevation_sources.contains("GLO-30"),
            "The fixture must supply real cached terrain: {}",
            physical.elevation_sources
        );
        let expected = physical.forward.received_level_dbm;
        let mut request = ScenarioRequest {
            desired_transmitter: measured_radio(0, 0.25, 0.25),
            receiver,
            frequency_mhz: 915.0,
            ambient_noise: ambient,
            settings,
            scenario: CoChannelScenario {
                background_policy: BackgroundPolicy::SelectedFloorExcludesInterferers,
                interferers: vec![crate::engine::interference::CoChannelInterferer {
                    id: "neighbor".into(),
                    name: "Neighbor".into(),
                    transmitter: source,
                    overlap_fraction: 1.0,
                }],
            },
        };
        let report = run(&engine, &request, &CancellationToken::new()).unwrap();
        assert!(report.legacy_link.is_some());
        assert_eq!(report.scenario.selected_background_dbm, -92.0);
        assert_eq!(
            report.scenario.contributions[0].received_power_dbm,
            Some(expected)
        );
        assert!(report.scenario.sinr_db.is_some());
        request.desired_transmitter.measured_noise_floors.clear();
        let one_way = run(&engine, &request, &CancellationToken::new()).unwrap();
        assert!(one_way.legacy_link.is_none());
        assert!(
            one_way
                .legacy_link_unavailable_reason
                .as_ref()
                .is_some_and(|reason| reason.contains("atmospheric"))
        );
        assert_eq!(
            one_way.scenario.selected_background_dbm,
            report.scenario.selected_background_dbm
        );
        assert_eq!(
            one_way.scenario.legacy_snr_db.to_bits(),
            report.scenario.legacy_snr_db.to_bits()
        );
        assert_eq!(one_way.scenario.sinr_db, report.scenario.sinr_db);
        let transmitter = &mut request.scenario.interferers[0].transmitter;
        transmitter.antenna_directional = true;
        transmitter.antenna_front_to_back_db = 40.0;
        transmitter.antenna_azimuth_deg = crate::graph::models::bearing_deg(
            transmitter.lat,
            transmitter.lon,
            request.receiver.lat,
            request.receiver.lon,
        );
        let toward = run(&engine, &request, &CancellationToken::new()).unwrap();
        request.scenario.interferers[0]
            .transmitter
            .antenna_azimuth_deg += 180.0;
        let null = run(&engine, &request, &CancellationToken::new()).unwrap();
        assert!(
            (toward.scenario.contributions[0].received_power_dbm.unwrap()
                - null.scenario.contributions[0].received_power_dbm.unwrap()
                - 40.0)
                .abs()
                < 1e-8
        );
        assert!(null.scenario.sinr_db.unwrap() > toward.scenario.sinr_db.unwrap());
        request.receiver.measured_noise_floors.clear();
        assert!(
            run(&engine, &request, &CancellationToken::new())
                .err()
                .unwrap()
                .contains("atmospheric"),
            "The actual desired receiver still requires a complete background"
        );
    }
}
