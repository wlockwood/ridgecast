//! Frozen Site Finder inputs. A completed scan never borrows editable controls.
use crate::engine::propagation::PropagationSettings;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile, SystemProfile};
use serde::{Deserialize, Serialize};

/// Maximum number of target points/nodes a single Target Points Site Finder scan can evaluate.
pub const MAX_TARGET_POINTS: usize = 64;

/// Which planning objective Site Finder optimizes when scoring candidate hexels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteScoringObjective {
    #[default]
    Geographic,
    Population,
    TargetPoints,
}

impl SiteScoringObjective {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Geographic => "Geographic coverage",
            Self::Population => "Population",
            Self::TargetPoints => "Target points",
        }
    }
}

/// How per-target fade margins are combined into a candidate hexel's raw score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetScoringMode {
    #[default]
    Balanced,
    Minimum,
    Mean,
    UsableSum,
}

impl TargetScoringMode {
    pub const ALL: [Self; 4] = [Self::Balanced, Self::Minimum, Self::Mean, Self::UsableSum];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced (capped at Good)",
            Self::Minimum => "Minimum fade margin",
            Self::Mean => "Average fade margin",
            Self::UsableSum => "Sum of usable margin",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::Minimum => "Minimum",
            Self::Mean => "Average",
            Self::UsableSum => "Usable sum",
        }
    }
}

/// One frozen target point or network node whose coverage a Site Finder scan evaluates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedSiteTarget {
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_node_id: Option<crate::graph::models::NodeId>,
    #[serde(default)]
    pub uses_node_radio: bool,
    pub receiver: ResolvedNodeProfile,
}

impl ResolvedSiteTarget {
    pub fn point(label: String, lat: f64, lon: f64, reference: &ResolvedNodeProfile) -> Self {
        Self {
            label,
            lat,
            lon,
            source_node_id: None,
            uses_node_radio: false,
            receiver: reference.clone(),
        }
    }

    pub fn node(
        mesh: &crate::graph::routing::MeshNetwork,
        id: crate::graph::models::NodeId,
        reference: &ResolvedNodeProfile,
    ) -> Option<Self> {
        let node = mesh.get_node(id)?;
        let mut target = Self::point(node.name.clone(), node.lat, node.lon, reference);
        target.source_node_id = Some(id);
        if node.node_type != crate::graph::models::NodeType::Marker {
            target.uses_node_radio = true;
            target.receiver = mesh.resolve_node(id)?;
        }
        Some(target)
    }
}

/// Direction of an evaluated path, relative to the candidate site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteTargetDirection {
    #[default]
    Downlink,
    Uplink,
    TwoWay,
}

impl SiteTargetDirection {
    pub const ALL: [Self; 3] = [Self::Downlink, Self::Uplink, Self::TwoWay];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Downlink => "Downlink",
            Self::Uplink => "Uplink",
            Self::TwoWay => "Two-way",
        }
    }

    pub const fn downlink(self) -> bool {
        !matches!(self, Self::Uplink)
    }

    pub const fn uplink(self) -> bool {
        !matches!(self, Self::Downlink)
    }
}

/// Frozen configuration for a Target Points Site Finder scan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetPointsAssumptions {
    pub mode: TargetScoringMode,
    #[serde(default)]
    pub direction: SiteTargetDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_fade_margin_db: Option<f64>,
    pub targets: Vec<ResolvedSiteTarget>,
}

impl TargetPointsAssumptions {
    /// Checks target count, coordinates, fade-margin gate, and frozen receiver profiles.
    pub fn validate(&self) -> Result<(), String> {
        if self.targets.is_empty() || self.targets.len() > MAX_TARGET_POINTS {
            return Err(format!(
                "Target points scan requires 1..={MAX_TARGET_POINTS} targets."
            ));
        }
        if let Some(min_margin) = self.min_fade_margin_db
            && (!min_margin.is_finite() || !(-100.0..=200.0).contains(&min_margin))
        {
            return Err("Minimum fade margin must be finite within -100..=200 dB.".into());
        }
        for target in &self.targets {
            if !target.lat.is_finite()
                || !target.lon.is_finite()
                || !(-90.0..=90.0).contains(&target.lat)
                || !(-180.0..=180.0).contains(&target.lon)
            {
                return Err("Target coordinates must be finite valid lat/lon values.".into());
            }
            validate_radio_profile("target receiver", &target.receiver)?;
        }
        Ok(())
    }
}

/// The scientific model selected for a scan, independent of available devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteScanMode {
    FullQuality,
    Fast,
}

impl SiteScanMode {
    /// Identity string stored in `SiteScanAssumptions::backend` and compared on reload, so it
    /// is part of the saved format. Changing the Fast model's numerics needs a new identity.
    pub const fn backend_identity(self) -> &'static str {
        match self {
            Self::FullQuality => "cpu",
            Self::Fast => "fast_cpu_gpu_v1",
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::FullQuality => "Full quality (CPU)",
            Self::Fast => "Fast (CPU + GPUs)",
        }
    }
}

/// Transmitter and reference receiver frozen into a scan. A missing or partial saved value
/// falls back to the original hard-coded radios, not to today's `Default`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default = "SiteFinderRadioAssumptions::legacy_default")]
pub struct SiteFinderRadioAssumptions {
    pub transmitter: ResolvedNodeProfile,
    pub receiver: ResolvedNodeProfile,
}

impl Default for SiteFinderRadioAssumptions {
    fn default() -> Self {
        let basic = &SystemProfile::builtin_catalog()[0];
        let pocket = SystemProfile::pocket_node();
        let mut transmitter = NodeProfile::default().resolve(Some(basic));
        transmitter.name.clone_from(&basic.name);
        let mut receiver = NodeProfile::default().resolve(Some(&pocket));
        receiver.name = pocket.name;
        Self {
            transmitter,
            receiver,
        }
    }
}

/// Range-checks a resolved radio profile so hand-edited or imported scans cannot feed NaN or
/// absurd values into the link budget.
pub(crate) fn validate_radio_profile(
    label: &str,
    radio: &ResolvedNodeProfile,
) -> Result<(), String> {
    for (name, value, min, max) in [
        ("height", radio.antenna_height_agl, 0.1, 3_000.0),
        ("power", radio.tx_power_dbm, -100.0, 100.0),
        ("gain", radio.antenna_gain_dbi, -100.0, 100.0),
        ("loss", radio.system_loss_db, 0.0, 300.0),
        ("sensitivity", radio.rx_sensitivity_dbm, -300.0, 100.0),
        ("noise figure", radio.receiver_noise_figure_db, 0.0, 100.0),
        ("bandwidth", radio.noise_equivalent_bandwidth_hz, 1.0, 1e9),
        ("azimuth", radio.antenna_azimuth_deg, 0.0, 360.0),
        ("tilt", radio.antenna_elevation_deg, -90.0, 90.0),
        (
            "front-to-back attenuation",
            radio.antenna_front_to_back_db,
            0.0,
            300.0,
        ),
    ] {
        if !value.is_finite() || !(min..=max).contains(&value) {
            return Err(format!(
                "Site Finder {label} {name} must be finite in {min}..={max}."
            ));
        }
    }
    Ok(())
}

impl SiteFinderRadioAssumptions {
    /// Old settings and scans without a radio snapshot retain their original
    /// transmitter and reference receiver rather than adopting new defaults.
    pub fn legacy_default() -> Self {
        let mut transmitter = NodeProfile::default().resolve(None);
        transmitter.name = "Legacy Site Finder transmitter".into();
        transmitter.tx_power_dbm = 30.0;
        transmitter.antenna_gain_dbi = 5.0;
        transmitter.system_loss_db = 2.0;
        transmitter.antenna_height_agl = 10.0;
        let mut receiver = transmitter.clone();
        receiver.name = "Legacy Site Finder reference receiver".into();
        receiver.antenna_height_agl = 2.0;
        receiver.rx_sensitivity_dbm = -100.0;
        receiver.receiver_noise_figure_db = 6.0;
        receiver.noise_equivalent_bandwidth_hz = 125_000.0;
        Self {
            transmitter,
            receiver,
        }
    }

    /// Range-checks every radio parameter (finite and within generous physical limits) so a
    /// hand-edited or imported scan cannot feed NaN or absurd values into the link budget.
    pub fn validate(&self) -> Result<(), String> {
        for (label, radio) in [
            ("transmitter", &self.transmitter),
            ("receiver", &self.receiver),
        ] {
            validate_radio_profile(label, radio)?;
        }
        Ok(())
    }

    /// True only when neither radio uses an elevation response, a custom antenna pattern, or a
    /// non-ground height reference: the Fast shader supports none of those.
    pub fn supports_gpu(&self) -> bool {
        [&self.transmitter, &self.receiver].iter().all(|radio| {
            !radio.has_elevation_response()
                && radio.antenna_pattern.is_none()
                && radio.antenna_height_reference == crate::graph::models::HeightReference::Ground
        })
    }

    /// Whether either radio has an azimuth, vertical, or measured antenna pattern.
    pub fn has_directional_pattern(&self) -> bool {
        self.transmitter.has_directional_pattern() || self.receiver.has_directional_pattern()
    }

    /// Geographic bearings stay fixed; hypothetical sites never re-aim radios.
    /// `bearing_deg` is transmitter-to-receiver; the receiver sees the reverse bearing and
    /// negated elevation. Returns the summed pattern offset in dB.
    pub fn directional_offset_db(&self, bearing_deg: f64, elevation_deg: f64) -> f64 {
        self.transmitter
            .pattern_offset_for_ray_db(bearing_deg, elevation_deg)
            + self
                .receiver
                .pattern_offset_for_ray_db((bearing_deg + 180.0).rem_euclid(360.0), -elevation_deg)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteOriginReference {
    Terrain,
    AverageTerrain,
    CanopyTop,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedSiteOrigin {
    pub lat: f64,
    pub lon: f64,
    /// Virtual profile origin, not a survey or a tower construction elevation.
    pub elevation_m: f64,
    pub reference: SiteOriginReference,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodePlanningOrigin {
    pub kind: String,
    pub candidate_id: Option<String>,
    pub note: String,
    pub evaluated_origin: Option<EvaluatedSiteOrigin>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SiteScanAssumptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<super::site_finder::constraints::PlacementReport>,
    pub version: u32,
    #[serde(default = "SiteFinderRadioAssumptions::legacy_default")]
    pub radio: SiteFinderRadioAssumptions,
    pub propagation: PropagationSettings,
    pub land_cover: super::landcover::LandCoverConfig,
    pub ambient_noise: super::ambient_noise::AmbientNoiseConfig,
    pub terrain_sources: serde_json::Value,
    pub population_sources: Vec<super::geodata_sources::PopulationSource>,
    pub bounds: (f64, f64, f64, f64),
    pub frequency_mhz: f64,
    pub range_m: f64,
    pub resolution_m: f64,
    pub thresholds_db: [f64; 3],
    pub sampling: super::site_finder::SiteSampleMode,
    pub use_land_cover_clutter: bool,
    pub grade_by_population: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_points: Option<TargetPointsAssumptions>,
    pub factor_in_noise: bool,
    /// Older scans did not exclude fully water candidate tiles.
    #[serde(default)]
    pub exclude_fully_water: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_source_identity: Option<String>,
    pub water_weight: f64,
    pub coastline_attenuation: bool,
    pub coastline_falloff_m: f64,
    pub backend: String,
    pub coverage_exclusion: Option<String>,
    #[serde(default)]
    pub coverage_cutoff_db: Option<f64>,
    pub cluster_jealousy: f32,
    pub cluster_radius: u32,
    pub refinement_depth: u32,
    /// Availability is described honestly; a scan does not imply surveyed data.
    pub data_availability: String,
}

impl SiteScanAssumptions {
    pub fn objective(&self) -> SiteScoringObjective {
        if self.target_points.is_some() {
            SiteScoringObjective::TargetPoints
        } else if self.grade_by_population {
            SiteScoringObjective::Population
        } else {
            SiteScoringObjective::Geographic
        }
    }

    /// Legacy GPU snapshots use the same approximate propagation family.
    /// Their retained `gpu` identity still selects the legacy execution path.
    pub fn scan_mode(&self) -> Result<SiteScanMode, String> {
        match self.backend.as_str() {
            "cpu" => Ok(SiteScanMode::FullQuality),
            "gpu" | "fast_cpu_gpu_v1" => Ok(SiteScanMode::Fast),
            _ => Err(format!(
                "Unsupported Site Finder model identity: {}",
                self.backend
            )),
        }
    }
    /// Checks a loaded snapshot before it is trusted; saved scans are user-editable files.
    pub fn validate(&self) -> Result<(), String> {
        self.scan_mode()?;
        if let Some(report) = &self.placement {
            if report.schema != 1
                || !report.settings.active()
                || report.reasons.len() > 128
                || report
                    .reasons
                    .iter()
                    .any(|(reason, &count)| reason.len() > 512 || count > 1_000_000)
                || [report.accepted, report.rejected, report.needs_review]
                    .iter()
                    .any(|&n| n > 1_000_000)
            {
                return Err("Unsupported placement report.".into());
            }
            report.settings.validate()?;
        }
        if self.version != 1 {
            return Err("Unsupported Site Finder assumptions version.".into());
        }
        self.radio.validate()?;
        if let Some(target_points) = &self.target_points {
            if self.scan_mode()? == SiteScanMode::Fast {
                return Err("Target points scans require Full quality (CPU).".into());
            }
            target_points.validate()?;
        }
        self.propagation.itm.validate()?;
        if self.propagation.model == super::propagation::PropagationModel::ItuRP1812Complete {
            self.propagation
                .p1812_complete
                .as_ref()
                .ok_or("Complete P.1812 scan inputs are missing")?
                .validate()?;
        }
        if let Some(atmospheric) = &self.ambient_noise.atmospheric {
            atmospheric.validate()?;
        }
        let (west, south, east, north) = self.bounds;
        if ![west, south, east, north]
            .iter()
            .all(|value| value.is_finite())
            || west < -180.0
            || east > 180.0
            || south < -90.0
            || north > 90.0
            || west > east
            || south > north
        {
            return Err("Invalid Site Finder assumption bounds.".into());
        }
        if !self.frequency_mhz.is_finite()
            || self.frequency_mhz <= 0.0
            || !self.range_m.is_finite()
            || self.range_m <= 0.0
            || !self.resolution_m.is_finite()
            || self.resolution_m <= 0.0
            || !self.thresholds_db.iter().all(|value| value.is_finite())
            // SNR grade thresholds must be in descending order.
            || self.thresholds_db[0] < self.thresholds_db[1]
            || self.thresholds_db[1] < self.thresholds_db[2]
            || !self.water_weight.is_finite()
            || !(0.0..=1.0).contains(&self.water_weight)
            || !self.cluster_jealousy.is_finite()
            || !(0.0..=1.0).contains(&self.cluster_jealousy)
            || self.cluster_radius > 32
            || self.refinement_depth > 5
        {
            return Err("Invalid Site Finder numerical assumptions.".into());
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_snapshot() -> SiteScanAssumptions {
    SiteScanAssumptions {
        version: 1,
        radio: Default::default(),
        propagation: Default::default(),
        land_cover: Default::default(),
        ambient_noise: Default::default(),
        terrain_sources: serde_json::to_value(super::terrain::TerrainManagerConfig::default())
            .unwrap(),
        population_sources: Vec::new(),
        bounds: (-122.1, 47.0, -122.0, 47.1),
        frequency_mhz: 915.0,
        range_m: 500.0,
        resolution_m: 100.0,
        thresholds_db: [20.0, 10.0, 0.0],
        sampling: super::site_finder::SiteSampleMode::HexCenter,
        use_land_cover_clutter: false,
        grade_by_population: false,
        target_points: None,
        factor_in_noise: false,
        exclude_fully_water: true,
        placement: None,
        water_source_identity: None,
        water_weight: 0.1,
        coastline_attenuation: false,
        coastline_falloff_m: 3000.0,
        backend: "cpu".into(),
        coverage_exclusion: None,
        coverage_cutoff_db: None,
        cluster_jealousy: 0.33,
        cluster_radius: 3,
        refinement_depth: 1,
        data_availability: "Synthetic fixture only".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_model_identity_round_trips_legacy_and_versioned_modes() {
        for (backend, mode) in [
            ("cpu", SiteScanMode::FullQuality),
            ("gpu", SiteScanMode::Fast),
            ("fast_cpu_gpu_v1", SiteScanMode::Fast),
        ] {
            let mut source = test_snapshot();
            source.backend = backend.into();
            let saved = serde_json::to_string(&source).unwrap();
            let loaded: SiteScanAssumptions = serde_json::from_str(&saved).unwrap();
            assert_eq!(loaded.backend, backend);
            assert_eq!(loaded.scan_mode().unwrap(), mode);
            assert!(loaded.validate().is_ok());
        }
        let mut unknown = test_snapshot();
        unknown.backend = "unqualified_future_model".into();
        assert!(unknown.scan_mode().is_err());
        assert!(unknown.validate().is_err());
    }
    #[test]
    fn legacy_radio_snapshot_matches_historical_constants() {
        let radio = serde_json::from_str::<SiteFinderRadioAssumptions>("{}").unwrap();
        assert_eq!(radio.transmitter.eirp(), 33.0);
        assert_eq!(radio.transmitter.antenna_height_agl, 10.0);
        assert_eq!(radio.receiver.antenna_height_agl, 2.0);
        assert_eq!(
            radio.receiver.antenna_gain_dbi - radio.receiver.system_loss_db,
            3.0
        );
        assert_eq!(radio.receiver.rx_sensitivity_dbm, -100.0);
        assert_eq!(radio.receiver.receiver_noise_figure_db, 6.0);
        assert_eq!(radio.transmitter.noise_equivalent_bandwidth_hz, 125_000.0);
        assert_eq!(radio.receiver.noise_equivalent_bandwidth_hz, 125_000.0);
        assert!(radio.validate().is_ok());
        assert_eq!(
            serde_json::from_str::<SiteFinderRadioAssumptions>("{}").unwrap(),
            radio
        );
    }
    #[test]
    fn pocket_defaults_new_scan_uses_basic_transmitter_and_pocket_receiver() {
        let radio = SiteFinderRadioAssumptions::default();
        assert_eq!(radio.transmitter.name, "Basic - Single-Story");
        assert_eq!(radio.transmitter.tx_power_dbm, 22.0);
        assert_eq!(radio.transmitter.antenna_gain_dbi, 2.0);
        assert_eq!(radio.transmitter.antenna_height_agl, 6.0);
        assert_eq!(radio.transmitter.noise_equivalent_bandwidth_hz, 62_500.0);
        assert_eq!(radio.receiver.name, "Pocket Node");
        assert_eq!(radio.receiver.tx_power_dbm, 22.0);
        assert_eq!(radio.receiver.antenna_gain_dbi, 0.0);
        assert_eq!(radio.receiver.antenna_height_agl, 1.0);
        assert_eq!(radio.receiver.system_loss_db, 0.0);
        assert_eq!(radio.receiver.rx_sensitivity_dbm, -100.0);
        assert_eq!(radio.receiver.noise_equivalent_bandwidth_hz, 62_500.0);
        assert!((radio.receiver.receiver_noise_figure_db - 26.021_199_826_559_25).abs() < 1e-9);
        assert!(radio.validate().is_ok());
        assert!(radio.supports_gpu());
    }
    #[test]
    fn pocket_defaults_missing_frozen_radio_keeps_legacy_assumptions() {
        let mut saved = serde_json::to_value(test_snapshot()).unwrap();
        saved.as_object_mut().unwrap().remove("radio");
        saved.as_object_mut().unwrap().remove("exclude_fully_water");
        let loaded: SiteScanAssumptions = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.radio.transmitter.eirp(), 33.0);
        assert_eq!(loaded.radio.transmitter.antenna_height_agl, 10.0);
        assert_eq!(loaded.radio.receiver.antenna_height_agl, 2.0);
        assert_eq!(
            loaded.radio.receiver.noise_equivalent_bandwidth_hz,
            125_000.0
        );
        assert_eq!(loaded.radio.receiver.receiver_noise_figure_db, 6.0);
        assert!(!loaded.exclude_fully_water);
    }
    #[test]
    fn pocket_defaults_saved_scan_radios_preserve_explicit_bandwidth_and_noise_figure() {
        let mut source = test_snapshot();
        source.radio.transmitter.noise_equivalent_bandwidth_hz = 250_000.0;
        source.radio.transmitter.receiver_noise_figure_db = 4.0;
        source.radio.receiver.noise_equivalent_bandwidth_hz = 500_000.0;
        source.radio.receiver.receiver_noise_figure_db = 7.0;
        let loaded: SiteScanAssumptions =
            serde_json::from_value(serde_json::to_value(&source).unwrap()).unwrap();
        assert_eq!(
            loaded.radio.transmitter.noise_equivalent_bandwidth_hz,
            250_000.0
        );
        assert_eq!(loaded.radio.transmitter.receiver_noise_figure_db, 4.0);
        assert_eq!(
            loaded.radio.receiver.noise_equivalent_bandwidth_hz,
            500_000.0
        );
        assert_eq!(loaded.radio.receiver.receiver_noise_figure_db, 7.0);
        assert!(loaded.exclude_fully_water);
        assert_eq!(loaded, source);
    }
    #[test]
    fn pocket_defaults_saved_radios_missing_bandwidth_keep_historical_bandwidth() {
        let mut saved = serde_json::to_value(SiteFinderRadioAssumptions::legacy_default()).unwrap();
        for endpoint in ["transmitter", "receiver"] {
            saved[endpoint]
                .as_object_mut()
                .unwrap()
                .remove("noise_equivalent_bandwidth_hz");
        }
        let radio: SiteFinderRadioAssumptions = serde_json::from_value(saved).unwrap();
        assert_eq!(radio.transmitter.noise_equivalent_bandwidth_hz, 125_000.0);
        assert_eq!(radio.receiver.noise_equivalent_bandwidth_hz, 125_000.0);
        assert_eq!(radio.receiver.receiver_noise_figure_db, 6.0);
        assert_eq!(radio.transmitter.eirp(), 33.0);
    }
    #[test]
    fn bearings_are_frozen_and_receive_direction_is_opposite() {
        let mut radio = SiteFinderRadioAssumptions::default();
        radio.receiver.antenna_directional = true;
        radio.receiver.antenna_azimuth_deg = 180.0;
        assert_eq!(radio.directional_offset_db(0.0, 0.0), 0.0);
        assert!(radio.directional_offset_db(180.0, 0.0) < -10.0);
        radio.transmitter.antenna_height_agl = f64::NAN;
        assert!(radio.validate().is_err());
    }

    #[test]
    fn has_directional_pattern_detects_azimuth_vertical_and_measured_patterns() {
        let omni = SiteFinderRadioAssumptions::legacy_default();
        assert!(!omni.has_directional_pattern());

        let mut dir_rx = omni.clone();
        dir_rx.receiver.antenna_directional = true;
        assert!(dir_rx.has_directional_pattern());

        let mut vert_tx = omni.clone();
        vert_tx.transmitter.antenna_vertical_response =
            Some(crate::graph::models::VerticalAntennaResponse::new(30.0, 20.0).unwrap());
        assert!(vert_tx.has_directional_pattern());

        let mut measured_rx = omni;
        measured_rx.receiver.antenna_pattern = Some(std::sync::Arc::new(
            crate::graph::models::MeasuredAntennaPattern {
                name: "test".into(),
                azimuth: Vec::new(),
                elevation: Vec::new(),
            },
        ));
        assert!(measured_rx.has_directional_pattern());
    }

    #[test]
    fn target_points_assumptions_validate_and_round_trip() {
        let target = ResolvedSiteTarget {
            label: "Point 1".into(),
            lat: 47.05,
            lon: -122.05,
            source_node_id: None,
            uses_node_radio: false,
            receiver: SiteFinderRadioAssumptions::default().receiver,
        };
        let mut snapshot = test_snapshot();
        assert_eq!(snapshot.objective(), SiteScoringObjective::Geographic);

        snapshot.target_points = Some(TargetPointsAssumptions {
            mode: TargetScoringMode::Balanced,
            direction: SiteTargetDirection::TwoWay,
            min_fade_margin_db: Some(10.0),
            targets: vec![target.clone()],
        });
        assert_eq!(snapshot.objective(), SiteScoringObjective::TargetPoints);
        assert!(snapshot.validate().is_ok());

        let json = serde_json::to_string(&snapshot).unwrap();
        let loaded: SiteScanAssumptions = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, snapshot);

        // Fast mode is rejected with TargetPoints.
        let mut fast = snapshot.clone();
        fast.backend = SiteScanMode::Fast.backend_identity().into();
        assert!(fast.validate().is_err());

        // Empty targets, >MAX_TARGET_POINTS, and non-finite fade margins are rejected.
        let mut empty = snapshot.clone();
        empty.target_points.as_mut().unwrap().targets.clear();
        assert!(empty.validate().is_err());

        let mut too_many = snapshot.clone();
        too_many.target_points.as_mut().unwrap().targets =
            vec![target.clone(); MAX_TARGET_POINTS + 1];
        assert!(too_many.validate().is_err());

        let mut nan_margin = snapshot.clone();
        nan_margin
            .target_points
            .as_mut()
            .unwrap()
            .min_fade_margin_db = Some(f64::NAN);
        assert!(nan_margin.validate().is_err());

        // Legacy JSON without target_points loads cleanly.
        let mut legacy = serde_json::to_value(test_snapshot()).unwrap();
        legacy.as_object_mut().unwrap().remove("target_points");
        let parsed: SiteScanAssumptions = serde_json::from_value(legacy).unwrap();
        assert!(parsed.target_points.is_none());
    }
}
