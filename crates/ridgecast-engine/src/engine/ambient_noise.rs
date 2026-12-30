//! Land-cover-based prior for median outdoor man-made radio noise.
//!
//! Land cover is only a proxy for source density.  The result is deliberately
//! kept separate from identifiable co-channel interference — a named
//! transmitter you could model as a link — and can always be replaced by a
//! compatible site measurement.
//!
//! That separation does *not* extend to the aggregate traffic in a shared band,
//! which is modeled here as a second, independent term.  P.372 and its
//! Hagn/NTIA extension were calibrated on incidental emitters (ignition, power
//! lines, switching supplies); their steep roll-off with frequency is a property
//! of *those* sources and says nothing about how many radios are transmitting
//! nearby.  The count of active devices does not thin out at 900 MHz — it tracks
//! how built up the ground is, which is what the density index already measures.
//! So [`SharedSpectrumBand`] reuses that index with its own per-band magnitude
//! and no frequency slope at all.
//!
//! A third mechanism, receiver desensitization from a high-power service in an
//! adjacent band, is modeled separately again: it is blocking rather than added
//! noise, so it degrades the receiver reference instead of being power-summed
//! into it.  All three are low-confidence priors that a band measurement should
//! displace.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Recorded in results so a change to the land-cover weights or formulas is visible in saved
/// explanations. Bump it when either changes.
pub const MODEL_VERSION: &str = "nlcd-ambient-rf-v2";
/// Thermal noise density kT0 at 290 K, in dBm per hertz.
pub const BOLTZMANN_290K_DBM_PER_HZ: f64 = -173.98;

/// Tunable parameters of the ambient noise model. Every field has a serde default so older
/// project files load unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AmbientNoiseConfig {
    /// Opt-in verified ITU atmospheric component at 20–30 MHz. Absent preserves legacy floors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atmospheric: Option<super::atmospheric::AtmosphericNoiseSettings>,
    #[serde(default = "default_model_version")]
    pub model_version: String,
    #[serde(default = "default_noise_weights")]
    pub landcover_noise_weights: HashMap<u8, f64>,
    #[serde(default = "default_local_radius_m")]
    pub local_radius_m: f64,
    #[serde(default = "default_context_radius_m")]
    pub context_radius_m: f64,
    #[serde(default = "default_local_blend")]
    pub local_blend: f64,
    #[serde(default = "default_minimum_coverage")]
    pub minimum_coverage_fraction: f64,
    /// Blend weight for WorldPop population data when available (0.0 = land cover only, 1.0 = population only).
    #[serde(default = "default_population_blend")]
    pub population_blend: f64,
    /// Population density in people/km² that maps to a 1.0 source density index (e.g. dense urban).
    #[serde(default = "default_population_reference_density")]
    pub population_reference_density: f64,
    /// Measurements older than this are retained but not selected automatically.
    /// Zero disables age checking.
    #[serde(default)]
    pub maximum_measurement_age_seconds: u64,
    /// Model in-band traffic on shared/unlicensed bands as a second noise term
    /// driven by the same source density index.
    #[serde(default = "default_shared_band_occupancy_enabled")]
    pub shared_band_occupancy_enabled: bool,
    /// Per-band occupancy references in dB above kTB at density index 1.0,
    /// keyed by band label. Overrides the built-in seed for that band.
    #[serde(default = "default_shared_band_occupancy_db")]
    pub shared_band_occupancy_db: HashMap<String, f64>,
    /// Receiver desensitization in dB at density index 1.0, applied only on
    /// bands that sit beside a high-power licensed service. Zero disables it.
    #[serde(default = "default_adjacent_band_desense_db")]
    pub adjacent_band_desense_db: f64,
}

impl Default for AmbientNoiseConfig {
    fn default() -> Self {
        Self {
            atmospheric: None,
            model_version: default_model_version(),
            landcover_noise_weights: default_noise_weights(),
            local_radius_m: default_local_radius_m(),
            context_radius_m: default_context_radius_m(),
            local_blend: default_local_blend(),
            minimum_coverage_fraction: default_minimum_coverage(),
            population_blend: default_population_blend(),
            population_reference_density: default_population_reference_density(),
            maximum_measurement_age_seconds: 0,
            shared_band_occupancy_enabled: default_shared_band_occupancy_enabled(),
            shared_band_occupancy_db: default_shared_band_occupancy_db(),
            adjacent_band_desense_db: default_adjacent_band_desense_db(),
        }
    }
}

fn default_model_version() -> String {
    MODEL_VERSION.to_owned()
}
fn default_local_radius_m() -> f64 {
    200.0
}
fn default_context_radius_m() -> f64 {
    1_000.0
}
fn default_local_blend() -> f64 {
    0.8
}
fn default_minimum_coverage() -> f64 {
    0.9
}
fn default_population_blend() -> f64 {
    0.2
}
fn default_population_reference_density() -> f64 {
    3_000.0
}

/// Relative man-made source density per NLCD class code, from 0.001 (open water) to 1.0
/// (high-intensity development). Classes absent from the map are treated as unknown.
pub fn default_noise_weights() -> HashMap<u8, f64> {
    [
        (11, 0.003),
        (12, 0.001),
        (21, 0.180),
        (22, 0.400),
        (23, 0.650),
        (24, 1.000),
        (31, 0.008),
        (41, 0.012),
        (42, 0.010),
        (43, 0.011),
        (51, 0.006),
        (52, 0.010),
        (71, 0.015),
        (72, 0.006),
        (73, 0.002),
        (74, 0.002),
        (81, 0.050),
        (82, 0.100),
        (90, 0.006),
        (95, 0.006),
    ]
    .into_iter()
    .collect()
}

/// Land area by NLCD class within a sampling region around a receiver.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LandCoverAreaHistogram {
    /// Intersected square meters by valid NLCD class. NoData is never present.
    pub area_by_class_m2: HashMap<u8, f64>,
    pub requested_area_m2: f64,
}

impl LandCoverAreaHistogram {
    /// Area-weighted source density of the region. `density_index` averages the weights over
    /// classes the model knows (0 to 1, 1 being solid development); `coverage_fraction` is the
    /// share of the requested area those classes cover, so callers can reject thin data.
    pub fn density(&self, weights: &HashMap<u8, f64>) -> NoiseDensity {
        // A class without a configured coefficient is unknown to this model,
        // just like raster NoData: it must not quietly become a zero weight.
        let usable_area_m2: f64 = self
            .area_by_class_m2
            .iter()
            .filter_map(|(class, area)| weights.contains_key(class).then_some(area))
            .sum();
        let weighted_area_m2: f64 = self
            .area_by_class_m2
            .iter()
            .filter_map(|(class, area)| weights.get(class).map(|weight| area * weight))
            .sum();
        NoiseDensity {
            source_units: weighted_area_m2 / 100.0,
            density_index: if usable_area_m2 > 0.0 {
                weighted_area_m2 / usable_area_m2
            } else {
                0.0
            },
            coverage_fraction: if self.requested_area_m2 > 0.0 {
                (usable_area_m2 / self.requested_area_m2).clamp(0.0, 1.0)
            } else {
                0.0
            },
            area_by_class_m2: self.area_by_class_m2.clone(),
        }
    }
}

/// Source density derived from a `LandCoverAreaHistogram`; see `LandCoverAreaHistogram::density`.
/// `source_units` is the weighted area divided by 100 m2.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NoiseDensity {
    pub source_units: f64,
    pub density_index: f64,
    pub coverage_fraction: f64,
    pub area_by_class_m2: HashMap<u8, f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManMadeNoiseBranch {
    P372,
    HagnNtia,
}

impl ManMadeNoiseBranch {
    pub const fn label(self) -> &'static str {
        match self {
            Self::P372 => "P.372",
            Self::HagnNtia => "Hagn/NTIA",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
/// City-environment external noise factor (Fam, dB above kT0B) at a frequency, with the ITU/NTIA
/// branch it came from. `incomplete_natural_noise` flags frequencies where natural noise matters
/// and is not included.
pub struct ManMadeNoiseReference {
    pub city_fam_db: f64,
    pub branch: ManMadeNoiseBranch,
    pub incomplete_natural_noise: bool,
}

/// Returns the city/business reference without extrapolating outside 0.3-1000 MHz (`None`
/// there). Up to 200 MHz it is the P.372 curve; above, the Hagn/NTIA extension. The two do not
/// join smoothly, so the value steps at 200 MHz; see docs/concepts/link-budget-and-noise.md.
pub fn city_reference(frequency_mhz: f64) -> Option<ManMadeNoiseReference> {
    if !frequency_mhz.is_finite() || !(0.3..=1_000.0).contains(&frequency_mhz) {
        return None;
    }
    if frequency_mhz <= 200.0 {
        Some(ManMadeNoiseReference {
            city_fam_db: 76.8 - 27.7 * frequency_mhz.log10(),
            branch: ManMadeNoiseBranch::P372,
            incomplete_natural_noise: frequency_mhz < 30.0,
        })
    } else {
        Some(ManMadeNoiseReference {
            city_fam_db: 49.2 - 15.8 * frequency_mhz.log10(),
            branch: ManMadeNoiseBranch::HagnNtia,
            incomplete_natural_noise: false,
        })
    }
}

/// An unlicensed band whose noise floor is normally set by other people's
/// transmissions rather than by unintentional radiation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SharedSpectrumBand {
    pub label: &'static str,
    /// Lower frequency boundary of the shared band allocation in megahertz.
    pub low_mhz: f64,
    /// Upper frequency boundary of the shared band allocation in megahertz.
    pub high_mhz: f64,
    /// Decibels above kTB contributed by in-band traffic at a source density
    /// index of 1.0 — solid high-intensity development.
    ///
    /// This is a **device-density proxy, not a P.372 quantity.** What it counts
    /// is how many radios are plausibly within earshot, which tracks how built
    /// up the ground is and does not roll off with frequency the way
    /// unintentional noise does. See [`NoiseModelConfidence`]: these are seeds
    /// for tuning against a measurement, not measurements themselves.
    pub occupancy_reference_db: f64,
    /// Whether a high-power licensed service sits close enough in frequency to
    /// block a receiver whose front end has limited selectivity.
    pub adjacent_high_power_service: bool,
}

/// Ranges are the allocations themselves, not a guess at where traffic sits:
/// occupancy in a shared band is spread across the whole of it by frequency
/// hopping and channel plans.
pub const SHARED_SPECTRUM_BANDS: [SharedSpectrumBand; 3] = [
    SharedSpectrumBand {
        label: "433 MHz ISM",
        low_mhz: 433.05,
        high_mhz: 434.79,
        occupancy_reference_db: 10.0,
        // Nothing high-power sits immediately beside it.
        adjacent_high_power_service: false,
    },
    SharedSpectrumBand {
        label: "863-870 MHz SRD",
        low_mhz: 863.0,
        high_mhz: 870.0,
        // Duty-cycle limits keep European SRD quieter than US ISM.
        occupancy_reference_db: 8.0,
        // GSM-900 uplink starts at 880 MHz.
        adjacent_high_power_service: true,
    },
    SharedSpectrumBand {
        label: "902-928 MHz ISM",
        low_mhz: 902.0,
        high_mhz: 928.0,
        occupancy_reference_db: 12.0,
        // Cellular downlink below (869-894) and SMR/paging above (928-941).
        adjacent_high_power_service: true,
    },
];

/// The shared band `frequency_mhz` falls in, if any.
pub fn shared_spectrum_band(frequency_mhz: f64) -> Option<SharedSpectrumBand> {
    if !frequency_mhz.is_finite() {
        return None;
    }
    SHARED_SPECTRUM_BANDS
        .iter()
        .find(|band| frequency_mhz >= band.low_mhz && frequency_mhz <= band.high_mhz)
        .copied()
}

fn default_shared_band_occupancy_enabled() -> bool {
    true
}

fn default_adjacent_band_desense_db() -> f64 {
    6.0
}

/// Per-band occupancy references, keyed by [`SharedSpectrumBand::label`]. A band
/// absent from the map falls back to its built-in seed, so a partial override is
/// enough to retune one band.
pub fn default_shared_band_occupancy_db() -> HashMap<String, f64> {
    SHARED_SPECTRUM_BANDS
        .iter()
        .map(|band| (band.label.to_owned(), band.occupancy_reference_db))
        .collect()
}

/// Whether a matching site measurement replaces the modeled floor.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoiseFloorMode {
    #[default]
    Automatic,
    ModeledOnly,
    MeasuredOverride,
}

impl NoiseFloorMode {
    pub const ALL: [Self; 3] = [Self::Automatic, Self::ModeledOnly, Self::MeasuredOverride];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic (prefer measurement)",
            Self::ModeledOnly => "Modeled only",
            Self::MeasuredOverride => "Measured override",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoiseStatistic {
    #[default]
    Median,
    P90,
    P95,
    Instantaneous,
}

impl NoiseStatistic {
    pub const ALL: [Self; 4] = [Self::Median, Self::P90, Self::P95, Self::Instantaneous];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Median => "Median",
            Self::P90 => "P90",
            Self::P95 => "P95",
            Self::Instantaneous => "Instantaneous",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// A site noise measurement. It applies only to a receiver with the same equipment
/// configuration, at a frequency it covers, and (unless `broadband_white_noise`) at the same
/// noise bandwidth.
pub struct MeasuredNoiseFloor {
    pub value_dbm: f64,
    /// Exact-channel measurement. May be absent when a declared range is present.
    #[serde(default)]
    pub center_frequency_hz: Option<f64>,
    #[serde(default)]
    pub frequency_range_hz: Option<[f64; 2]>,
    pub noise_equivalent_bandwidth_hz: f64,
    #[serde(default)]
    pub statistic: NoiseStatistic,
    /// Unix timestamp in seconds. Zero means unknown.
    #[serde(default)]
    pub measured_at: u64,
    #[serde(default)]
    pub duration_seconds: f64,
    #[serde(default)]
    pub equipment_configuration_id: String,
    #[serde(default)]
    pub broadband_white_noise: bool,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
/// Where the effective noise floor came from.
pub enum NoiseFloorSource {
    Modeled,
    MeasuredOverride,
    ReceiverFallback,
}

impl NoiseFloorSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Modeled => "modeled",
            Self::MeasuredOverride => "measured override",
            Self::ReceiverFallback => "receiver fallback",
        }
    }
}

/// Everything behind one noise-floor result, kept so the UI can show how the number was built.
/// Levels are in dBm unless the name says dB. `effective_noise_floor_dbm` is what calculations
/// use; `modeled_noise_floor_dbm` is what the model alone would give.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NoiseFloorExplanation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atmospheric: Option<super::atmospheric::AtmosphericStatus>,
    pub landcover_noise_model_version: String,
    pub model_confidence: NoiseModelConfidence,
    pub frequency_mhz: f64,
    pub receiver_noise_figure_db: f64,
    pub noise_equivalent_bandwidth_hz: f64,
    pub equipment_configuration_id: String,
    pub local_radius_m: f64,
    pub context_radius_m: f64,
    pub local_blend: f64,
    pub local_density: NoiseDensity,
    pub context_density: Option<NoiseDensity>,
    pub locality_sensitivity: Option<f64>,
    pub man_made_noise_density_index: Option<f64>,
    pub landcover_noise_coverage_fraction: f64,
    pub reference_branch: Option<ManMadeNoiseBranch>,
    pub city_reference_fam_db: Option<f64>,
    pub man_made_fam_db: Option<f64>,
    pub receiver_reference_noise_floor_dbm: f64,
    pub estimated_man_made_noise_dbm: Option<f64>,
    pub modeled_noise_floor_dbm: f64,
    pub effective_noise_floor_dbm: f64,
    pub environmental_noise_penalty_db: f64,
    pub noise_floor_source: NoiseFloorSource,
    pub selected_measurement: Option<MeasuredNoiseFloor>,
    #[serde(default)]
    pub population_density_per_km2: Option<f64>,
    #[serde(default)]
    pub population_noise_index: Option<f64>,
    #[serde(default)]
    pub population_blend: f64,
    /// Label of the shared band this frequency sits in, if any.
    #[serde(default)]
    pub shared_band: Option<String>,
    /// dB above kTB that band's traffic contributes at density index 1.0.
    #[serde(default)]
    pub shared_band_occupancy_reference_db: Option<f64>,
    /// Modeled in-band traffic power. `None` when the band is not shared, the
    /// term is disabled, or no density was usable.
    #[serde(default)]
    pub estimated_in_band_occupancy_dbm: Option<f64>,
    /// Receiver degradation from an adjacent high-power service. Already included in
    /// `modeled_noise_floor_dbm` (added to the receiver reference before the noise terms are
    /// power-summed), not in `receiver_reference_noise_floor_dbm` itself. Zero when it does not
    /// apply.
    #[serde(default)]
    pub adjacent_band_desense_db: f64,
    pub warnings: Vec<String>,
}

impl NoiseFloorExplanation {
    /// The floor in dBm, or `None` when it would be misleading to use: non-finite, or modeled
    /// with a requested atmospheric term that could not be computed.
    ///
    /// A measured total floor is complete independently of optional components.
    /// A modeled floor cannot claim a requested but unavailable atmospheric term.
    pub fn complete_noise_floor_dbm(&self) -> Option<f64> {
        let atmospheric_unavailable = matches!(
            self.atmospheric,
            Some(super::atmospheric::AtmosphericStatus::Unavailable { .. })
        );
        (self.effective_noise_floor_dbm.is_finite()
            && (!atmospheric_unavailable
                || self.noise_floor_source == NoiseFloorSource::MeasuredOverride))
            .then_some(self.effective_noise_floor_dbm)
    }
}

/// Compact noise values retained with each directed link. The full spatial
/// explanation is cached once per receiving node instead of being duplicated
/// into every incoming edge and serialized network file.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct NoiseFloorSelection {
    pub modeled_noise_floor_dbm: f64,
    pub effective_noise_floor_dbm: f64,
    pub source: NoiseFloorSource,
}

impl From<&NoiseFloorExplanation> for NoiseFloorSelection {
    fn from(explanation: &NoiseFloorExplanation) -> Self {
        Self {
            modeled_noise_floor_dbm: explanation.modeled_noise_floor_dbm,
            effective_noise_floor_dbm: explanation.effective_noise_floor_dbm,
            source: explanation.noise_floor_source,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoiseModelConfidence {
    Low,
}

impl NoiseModelConfidence {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "low confidence",
        }
    }
}

/// Inputs to `calculate_noise_floor`. Pure data: no I/O happens while evaluating it.
pub struct NoiseFloorInput<'a> {
    pub receiver_coordinate: Option<(f64, f64)>,
    pub frequency_mhz: f64,
    pub receiver_noise_figure_db: f64,
    pub noise_equivalent_bandwidth_hz: f64,
    pub equipment_configuration_id: &'a str,
    pub mode: NoiseFloorMode,
    pub measurements: &'a [MeasuredNoiseFloor],
    pub local: &'a LandCoverAreaHistogram,
    pub context: Option<&'a LandCoverAreaHistogram>,
    pub population_density_per_km2: Option<f64>,
    pub now_unix_seconds: u64,
}

/// Sums two powers given in dBm. Negative infinity (no power) is the identity.
fn power_add_dbm(a: f64, b: f64) -> f64 {
    if a == f64::NEG_INFINITY {
        return b;
    }
    if b == f64::NEG_INFINITY {
        return a;
    }
    let peak = a.max(b);
    peak + 10.0 * (10.0_f64.powf((a - peak) / 10.0) + 10.0_f64.powf((b - peak) / 10.0)).log10()
}

/// Bandwidths match within 0.5 percent, so a rounded value still counts as the same channel.
fn bandwidth_matches(measured_hz: f64, target_hz: f64) -> bool {
    measured_hz.is_finite()
        && target_hz.is_finite()
        && measured_hz > 0.0
        && target_hz > 0.0
        && ((measured_hz - target_hz).abs() / target_hz) <= 0.005
}

/// Rank of how precisely the measurement applies at `target_hz`: 0 for an exact center
/// frequency (within 1 Hz), 1 for a declared range containing it, `None` if neither.
fn measurement_frequency_specificity(
    measurement: &MeasuredNoiseFloor,
    target_hz: f64,
) -> Option<u8> {
    if let Some(center) = measurement.center_frequency_hz
        && (center - target_hz).abs() <= 1.0
    {
        return Some(0);
    }
    measurement.frequency_range_hz.and_then(|range| {
        let low = range[0].min(range[1]);
        let high = range[0].max(range[1]);
        (target_hz >= low && target_hz <= high).then_some(1)
    })
}

/// The best usable measurement and its value in dBm at the input's bandwidth. Prefers the
/// most frequency-specific, then the newest. A broadband white-noise measurement at another
/// bandwidth is scaled by the bandwidth ratio; any other mismatch excludes it.
fn compatible_measurement(
    input: &NoiseFloorInput<'_>,
    config: &AmbientNoiseConfig,
) -> Option<(MeasuredNoiseFloor, f64)> {
    let target_hz = input.frequency_mhz * 1.0e6;
    let mut compatible: Vec<_> = input
        .measurements
        .iter()
        .filter_map(|measurement| {
            let specificity = measurement_frequency_specificity(measurement, target_hz)?;
            if measurement.equipment_configuration_id != input.equipment_configuration_id {
                return None;
            }
            if config.maximum_measurement_age_seconds > 0
                && measurement.measured_at > 0
                && input
                    .now_unix_seconds
                    .saturating_sub(measurement.measured_at)
                    > config.maximum_measurement_age_seconds
            {
                return None;
            }
            let value = if bandwidth_matches(
                measurement.noise_equivalent_bandwidth_hz,
                input.noise_equivalent_bandwidth_hz,
            ) {
                measurement.value_dbm
            } else if measurement.broadband_white_noise
                && measurement.noise_equivalent_bandwidth_hz > 0.0
                && input.noise_equivalent_bandwidth_hz > 0.0
            {
                measurement.value_dbm
                    + 10.0
                        * (input.noise_equivalent_bandwidth_hz
                            / measurement.noise_equivalent_bandwidth_hz)
                            .log10()
            } else {
                return None;
            };
            Some((
                specificity,
                std::cmp::Reverse(measurement.measured_at),
                measurement.clone(),
                value,
            ))
        })
        .collect();
    compatible.sort_by_key(|entry| (entry.0, entry.1));
    compatible
        .into_iter()
        .next()
        .map(|entry| (entry.2, entry.3))
}

/// Builds the noise floor from already-sampled land cover and measurements: the receiver
/// reference (kTB plus noise figure) power-summed with the man-made, in-band, and atmospheric
/// terms that apply, or replaced by a compatible measurement. Falls back to the bare receiver
/// reference, with warnings, when data is missing. Cheap and I/O-free, unlike
/// `calculate_for_receiver`, which gathers the inputs.
pub fn calculate_noise_floor(
    input: NoiseFloorInput<'_>,
    config: &AmbientNoiseConfig,
) -> NoiseFloorExplanation {
    let bandwidth_hz = if input.noise_equivalent_bandwidth_hz.is_finite()
        && input.noise_equivalent_bandwidth_hz > 0.0
    {
        input.noise_equivalent_bandwidth_hz
    } else {
        1.0
    };
    let receiver_nf = if input.receiver_noise_figure_db.is_finite() {
        input.receiver_noise_figure_db.max(0.0)
    } else {
        0.0
    };
    let ktb_dbm = BOLTZMANN_290K_DBM_PER_HZ + 10.0 * bandwidth_hz.log10();
    let receiver_reference = ktb_dbm + receiver_nf;
    let local = input.local.density(&config.landcover_noise_weights);
    let context = input
        .context
        .map(|histogram| histogram.density(&config.landcover_noise_weights));
    let blend = config.local_blend.clamp(0.0, 1.0);
    let nlcd_site_density = context.as_ref().map_or(local.density_index, |context| {
        blend * local.density_index + (1.0 - blend) * context.density_index
    });
    // Floor on the reference density so a misconfigured tiny value cannot saturate the index.
    let pop_index = input.population_density_per_km2.map(|pop_density| {
        let ref_density = config.population_reference_density.max(100.0);
        (pop_density / ref_density).clamp(0.0, 1.0)
    });
    let coverage = context.as_ref().map_or(local.coverage_fraction, |context| {
        blend * local.coverage_fraction + (1.0 - blend) * context.coverage_fraction
    });
    let locality_sensitivity = context
        .as_ref()
        .map(|context| (local.density_index - context.density_index).abs());
    let reference = city_reference(input.frequency_mhz);
    let mut warnings = Vec::new();
    if reference.is_none() {
        warnings.push(
            "Frequency is outside the 0.3-1000 MHz model range; receiver baseline used.".to_owned(),
        );
    }
    let atmospheric = config.atmospheric.as_ref().map(|settings| {
        let result = input
            .receiver_coordinate
            .ok_or_else(|| "Atmospheric noise requires receiver coordinates".to_owned())
            .and_then(|coordinate| {
                super::atmospheric::evaluate(settings, coordinate, input.frequency_mhz)
            });
        match result {
            Ok(estimate) => super::atmospheric::AtmosphericStatus::Available {
                noise_dbm: ktb_dbm + estimate.median_fam_db,
                estimate,
            },
            Err(reason) => {
                warnings.push(reason.clone());
                super::atmospheric::AtmosphericStatus::Unavailable { reason }
            }
        }
    });
    let atmospheric_dbm = match &atmospheric {
        Some(super::atmospheric::AtmosphericStatus::Available { noise_dbm, .. }) => {
            Some(*noise_dbm)
        }
        _ => None,
    };
    if atmospheric_dbm.is_some() {
        warnings.push("P.372 atmospheric component included; galactic noise and ionospheric propagation are not modeled. A band measurement remains preferable.".into());
    } else if reference.is_some_and(|reference| reference.incomplete_natural_noise) {
        warnings.push("Below 30 MHz this is not a complete expected floor until atmospheric noise is modeled.".to_owned());
    }
    let nlcd_usable = coverage >= config.minimum_coverage_fraction.clamp(0.0, 1.0);

    // Land cover and population are independent views of the same source
    // density, so a gap in one is not a reason to discard the other. Where
    // land cover is unavailable, population can still provide useful context.
    let (site_density, pop_blend, density_usable) = match (nlcd_usable, pop_index) {
        (true, Some(population_index)) => {
            let blend = config.population_blend.clamp(0.0, 1.0);
            (
                (1.0 - blend) * nlcd_site_density + blend * population_index,
                blend,
                true,
            )
        }
        (true, None) => (nlcd_site_density, 0.0, true),
        (false, Some(population_index)) => (population_index, 1.0, true),
        (false, None) => (nlcd_site_density, 0.0, false),
    };

    if !nlcd_usable {
        warnings.push(format!(
            "Land-cover sample coverage is {:.1}%, below the {:.1}% minimum; {}.",
            coverage * 100.0,
            config.minimum_coverage_fraction * 100.0,
            if pop_index.is_some() {
                "population density used alone"
            } else {
                "receiver baseline used"
            }
        ));
    }

    let (fam_manmade, manmade_dbm) = if let Some(reference) = reference
        && density_usable
        && site_density > 0.0
    {
        let fam = reference.city_fam_db + 10.0 * site_density.log10();
        (Some(fam), Some(ktb_dbm + fam))
    } else {
        (None, None)
    };
    let band = shared_spectrum_band(input.frequency_mhz);

    // In-band traffic. Scaled by the same density index as the P.372 term —
    // built-up ground means more radios — but with a per-band magnitude and no
    // frequency slope, because device count does not roll off the way
    // unintentional emissions do.
    let (occupancy_reference_db, occupancy_dbm) = match band {
        Some(band)
            if config.shared_band_occupancy_enabled && density_usable && site_density > 0.0 =>
        {
            let reference = config
                .shared_band_occupancy_db
                .get(band.label)
                .copied()
                .filter(|value| value.is_finite())
                .unwrap_or(band.occupancy_reference_db);
            (
                Some(reference),
                Some(ktb_dbm + reference + 10.0 * site_density.log10()),
            )
        }
        _ => (None, None),
    };

    // Blocking, not noise: a strong neighbour drives the front end out of its
    // linear range, so it costs the receiver noise figure rather than adding
    // power to the band. Linear in the density index, because cell sites track
    // development the same way everything else here does.
    let desense_db = match band {
        // The density is clamped to 0..=1, so this never exceeds the configured desense.
        Some(band) if band.adjacent_high_power_service && density_usable => {
            config.adjacent_band_desense_db.max(0.0) * site_density.clamp(0.0, 1.0)
        }
        _ => 0.0,
    };

    let modeled = [manmade_dbm, occupancy_dbm, atmospheric_dbm]
        .into_iter()
        .flatten()
        .fold(receiver_reference + desense_db, power_add_dbm);
    let compatible = compatible_measurement(&input, config);
    if !input.measurements.is_empty() && compatible.is_none() {
        warnings.push("No measurement matches this frequency, bandwidth, equipment configuration, and age policy.".to_owned());
    }
    let use_measurement = input.mode != NoiseFloorMode::ModeledOnly && compatible.is_some();
    if input.mode == NoiseFloorMode::MeasuredOverride && compatible.is_none() {
        warnings.push("Measured override was requested but no compatible measurement exists; model fallback used.".to_owned());
    }
    // Only worth saying when the answer is actually modeled: a measurement
    // taken in the band already contains the traffic this describes.
    if !use_measurement && let Some(band) = band {
        let label = band.label;
        if occupancy_dbm.is_some() {
            warnings.push(format!(
                "{label}: in-band traffic is estimated from development density, not \
                 measured. It is usually the largest term here and the least certain one; \
                 record a band measurement before trusting the absolute floor."
            ));
        } else if config.shared_band_occupancy_enabled {
            warnings.push(format!(
                "{label}: no usable land cover or population data, so in-band traffic could \
                 not be estimated. The modeled floor is a lower bound on this band."
            ));
        } else {
            warnings.push(format!(
                "{label}: in-band occupancy modeling is off, so other users' traffic \
                 — normally the largest term on this band — is not included."
            ));
        }
    }
    let (effective, source, selected_measurement) = if use_measurement {
        let (measurement, value) = compatible.expect("checked above");
        (value, NoiseFloorSource::MeasuredOverride, Some(measurement))
    } else {
        let source = if atmospheric_dbm.is_some()
            || (density_usable && (reference.is_some() || occupancy_dbm.is_some()))
        {
            NoiseFloorSource::Modeled
        } else {
            NoiseFloorSource::ReceiverFallback
        };
        (modeled, source, None)
    };

    NoiseFloorExplanation {
        atmospheric,
        landcover_noise_model_version: config.model_version.clone(),
        model_confidence: NoiseModelConfidence::Low,
        frequency_mhz: input.frequency_mhz,
        receiver_noise_figure_db: receiver_nf,
        noise_equivalent_bandwidth_hz: bandwidth_hz,
        equipment_configuration_id: input.equipment_configuration_id.to_owned(),
        local_radius_m: config.local_radius_m,
        context_radius_m: config.context_radius_m,
        local_blend: blend,
        local_density: local,
        context_density: context,
        locality_sensitivity,
        man_made_noise_density_index: (reference.is_some() && density_usable)
            .then_some(site_density),
        landcover_noise_coverage_fraction: coverage,
        reference_branch: reference.map(|reference| reference.branch),
        city_reference_fam_db: reference.map(|reference| reference.city_fam_db),
        man_made_fam_db: fam_manmade,
        receiver_reference_noise_floor_dbm: receiver_reference,
        estimated_man_made_noise_dbm: manmade_dbm,
        modeled_noise_floor_dbm: modeled,
        effective_noise_floor_dbm: effective,
        environmental_noise_penalty_db: modeled - receiver_reference,
        noise_floor_source: source,
        selected_measurement,
        population_density_per_km2: input.population_density_per_km2,
        population_noise_index: pop_index,
        population_blend: pop_blend,
        shared_band: band.map(|band| band.label.to_owned()),
        shared_band_occupancy_reference_db: occupancy_reference_db,
        estimated_in_band_occupancy_dbm: occupancy_dbm,
        adjacent_band_desense_db: desense_db,
        warnings,
    }
}

/// Samples the two configured land-cover regions and evaluates a resolved receiver.
/// Call only from a worker: on a cold cache the land-cover manager may perform
/// disk or network I/O.
pub fn calculate_for_node(
    node: &crate::graph::models::ResolvedNodeProfile,
    frequency_mhz: f64,
    land_cover: &crate::engine::landcover::LandCoverManager,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    config: &AmbientNoiseConfig,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> NoiseFloorExplanation {
    calculate_for_receiver(
        ReceiverNoiseLocation {
            radio: node,
            coordinate: (node.lat, node.lon),
        },
        frequency_mhz,
        land_cover,
        pop_mgr,
        config,
        cancel_flag,
        active_version,
    )
}

/// A borrowed radio and its actual receiving location. Coverage uses one radio
/// template at many locations without copying its measured antenna pattern.
#[derive(Clone, Copy)]
pub struct ReceiverNoiseLocation<'a> {
    pub radio: &'a crate::graph::models::ResolvedNodeProfile,
    pub coordinate: (f64, f64),
}

/// Worker-only receiver noise evaluation with independently specified geography.
/// Measurements retain the same equipment compatibility and selection rules as
/// [`calculate_for_node`].
pub fn calculate_for_receiver(
    receiver: ReceiverNoiseLocation<'_>,
    frequency_mhz: f64,
    land_cover: &crate::engine::landcover::LandCoverManager,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    config: &AmbientNoiseConfig,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> NoiseFloorExplanation {
    calculate_for_receiver_at(
        receiver,
        frequency_mhz,
        land_cover,
        pop_mgr,
        config,
        None,
        &|| {
            cancel_flag.is_some_and(|flag| {
                flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
            })
        },
    )
}

/// Multi-path jobs can pin one measurement-age cutoff and forward their
/// cancellation callback through both annuli and population raster walks.
/// Discard the returned explanation when canceled.
pub(crate) fn calculate_for_receiver_at(
    receiver: ReceiverNoiseLocation<'_>,
    frequency_mhz: f64,
    land_cover: &crate::engine::landcover::LandCoverManager,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    config: &AmbientNoiseConfig,
    reference_unix_seconds: Option<u64>,
    canceled: &dyn Fn() -> bool,
) -> NoiseFloorExplanation {
    let node = receiver.radio;
    let (lat, lon) = receiver.coordinate;
    let local_radius = config.local_radius_m.max(1.0);
    let context_radius = config.context_radius_m.max(local_radius);
    let local =
        land_cover.ambient_noise_area_histogram_cancellable(lat, lon, 0.0, local_radius, canceled);
    let context = (context_radius > local_radius && !canceled()).then(|| {
        land_cover.ambient_noise_area_histogram_cancellable(
            lat,
            lon,
            local_radius,
            context_radius,
            canceled,
        )
    });
    let population_density_per_km2 = pop_mgr.filter(|_| !canceled()).and_then(|mgr| {
        mgr.population_density_in_circle_cancellable(lat, lon, local_radius, canceled)
    });
    let now_unix_seconds = reference_unix_seconds.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs())
    });
    calculate_noise_floor(
        NoiseFloorInput {
            receiver_coordinate: Some(receiver.coordinate),
            frequency_mhz,
            receiver_noise_figure_db: node.receiver_noise_figure_db,
            noise_equivalent_bandwidth_hz: node.noise_equivalent_bandwidth_hz,
            equipment_configuration_id: &node.equipment_configuration_id,
            mode: node.noise_floor_mode,
            measurements: &node.measured_noise_floors,
            local: &local,
            context: context.as_ref(),
            population_density_per_km2,
            now_unix_seconds,
        },
        config,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atmospheric_power_is_linear_and_measured_floor_keeps_precedence() {
        let config = AmbientNoiseConfig {
            atmospheric: Some(super::super::atmospheric::AtmosphericNoiseSettings::prepared(1, 0)),
            ..Default::default()
        };
        let local = LandCoverAreaHistogram::default();
        let mut measurements = Vec::new();
        let evaluate = |measurements: &[MeasuredNoiseFloor], coordinate| {
            calculate_noise_floor(
                NoiseFloorInput {
                    receiver_coordinate: coordinate,
                    frequency_mhz: 25.0,
                    receiver_noise_figure_db: 2.0,
                    noise_equivalent_bandwidth_hz: 125_000.0,
                    equipment_configuration_id: "radio-a",
                    mode: NoiseFloorMode::Automatic,
                    measurements,
                    local: &local,
                    context: None,
                    population_density_per_km2: None,
                    now_unix_seconds: 0,
                },
                &config,
            )
        };
        let modeled = evaluate(&measurements, Some((40.0, 165.0)));
        let ktb = BOLTZMANN_290K_DBM_PER_HZ + 10.0 * 125_000.0_f64.log10();
        let natural = ktb + 4.53519703395833;
        let expected =
            10.0 * (10.0_f64.powf((ktb + 2.0) / 10.0) + 10.0_f64.powf(natural / 10.0)).log10();
        assert!((modeled.modeled_noise_floor_dbm - expected).abs() < 1e-10);
        assert!(matches!(
            modeled.atmospheric,
            Some(super::super::atmospheric::AtmosphericStatus::Available { .. })
        ));
        let unknown = evaluate(&measurements, None);
        assert_eq!(unknown.complete_noise_floor_dbm(), None);
        assert!(matches!(
            unknown.atmospheric,
            Some(super::super::atmospheric::AtmosphericStatus::Unavailable { .. })
        ));
        let measurement: MeasuredNoiseFloor = serde_json::from_value(serde_json::json!({"center_frequency_hz":25000000.0,"noise_equivalent_bandwidth_hz":125000.0,"equipment_configuration_id":"radio-a","value_dbm":-92.0})).unwrap();
        measurements.push(measurement);
        let measured = evaluate(&measurements, Some((40.0, 165.0)));
        assert_eq!(measured.effective_noise_floor_dbm, -92.0);
        assert_eq!(measured.complete_noise_floor_dbm(), Some(-92.0));
        assert_eq!(
            evaluate(&measurements, None).complete_noise_floor_dbm(),
            Some(-92.0)
        );
        assert_eq!(
            measured.noise_floor_source,
            NoiseFloorSource::MeasuredOverride
        );
    }

    fn histogram(mixture: &[(u8, f64)]) -> LandCoverAreaHistogram {
        LandCoverAreaHistogram {
            area_by_class_m2: mixture.iter().copied().collect(),
            requested_area_m2: mixture.iter().map(|(_, area)| area).sum(),
        }
    }

    /// P.372 in isolation: 910.525 MHz is inside the 902-928 ISM band, so the
    /// shared-band terms are switched off here to keep this a check of the
    /// unintentional-noise path alone. The combined behaviour has its own test.
    fn unintentional_noise_only_config() -> AmbientNoiseConfig {
        AmbientNoiseConfig {
            shared_band_occupancy_enabled: false,
            adjacent_band_desense_db: 0.0,
            ..AmbientNoiseConfig::default()
        }
    }

    fn calculate(mixture: &[(u8, f64)], nf: f64) -> NoiseFloorExplanation {
        let histogram = histogram(mixture);
        calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: nf,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &histogram,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &unintentional_noise_only_config(),
        )
    }

    #[test]
    fn reference_branches_meet_at_the_documented_boundary() {
        let p372 = city_reference(200.0).unwrap();
        let hagn = city_reference(200.000_001).unwrap();
        assert_eq!(p372.branch, ManMadeNoiseBranch::P372);
        assert_eq!(hagn.branch, ManMadeNoiseBranch::HagnNtia);
        assert!((p372.city_fam_db - hagn.city_fam_db).abs() < 0.3);
        assert!(city_reference(0.299).is_none());
        assert!(city_reference(1_000.001).is_none());
    }

    #[test]
    fn nlcd_anchor_classes_retain_the_seed_weights() {
        let weights = default_noise_weights();
        assert_eq!(weights[&24], 1.0);
        assert_eq!(weights[&22], 0.4);
        assert_eq!(weights[&82], 0.1);
        for class in [24, 22, 82] {
            let density = histogram(&[(class, 12_345.0)]).density(&weights);
            assert!((density.density_index - weights[&class]).abs() < 1e-12);
            assert!((density.source_units - weights[&class] * 123.45).abs() < 1e-12);
        }
    }

    #[test]
    fn density_is_area_normalized_and_nodata_is_excluded() {
        let a = histogram(&[(24, 100.0)]).density(&default_noise_weights());
        let b = histogram(&[(24, 10_000.0)]).density(&default_noise_weights());
        assert_eq!(a.density_index, b.density_index);
        let partial = LandCoverAreaHistogram {
            area_by_class_m2: [(24, 50.0)].into_iter().collect(),
            requested_area_m2: 100.0,
        };
        let partial_density = partial.density(&default_noise_weights());
        assert_eq!(partial_density.coverage_fraction, 0.5);
        assert_eq!(partial_density.density_index, 1.0);
    }

    #[test]
    fn synthetic_mixtures_are_monotonic_and_match_reasonableness_table() {
        let cases = [
            (vec![(42, 90.0), (52, 10.0)], 0.0100, 0.05),
            (vec![(82, 80.0), (81, 10.0), (71, 10.0)], 0.0865, 0.40),
            (vec![(22, 50.0), (82, 30.0), (21, 20.0)], 0.2660, 1.12),
            (vec![(22, 60.0), (23, 20.0), (21, 20.0)], 0.4060, 1.61),
            (vec![(24, 60.0), (23, 30.0), (21, 10.0)], 0.8130, 2.79),
            (vec![(24, 100.0)], 1.0, 3.24),
        ];
        let mut previous = f64::NEG_INFINITY;
        for (mixture, expected_density, expected_penalty) in cases {
            let result = calculate(&mixture, 2.0);
            assert!((result.man_made_noise_density_index.unwrap() - expected_density).abs() < 1e-6);
            assert!((result.environmental_noise_penalty_db - expected_penalty).abs() < 0.02);
            assert!(result.modeled_noise_floor_dbm > previous);
            previous = result.modeled_noise_floor_dbm;
        }
    }

    fn calculate_with_population(
        mixture: &[(u8, f64)],
        requested_area_m2: f64,
        population_density_per_km2: Option<f64>,
    ) -> NoiseFloorExplanation {
        let local = LandCoverAreaHistogram {
            area_by_class_m2: mixture.iter().copied().collect(),
            requested_area_m2,
        };
        calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 146.0,
                receiver_noise_figure_db: 6.0,
                noise_equivalent_bandwidth_hz: 12_500.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &local,
                context: None,
                population_density_per_km2,
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        )
    }

    #[test]
    fn shared_band_traffic_is_declared_missing_rather_than_implied_to_be_modeled() {
        let band = shared_spectrum_band(915.0).unwrap();
        assert_eq!(band.label, "902-928 MHz ISM");
        assert!(band.adjacent_high_power_service);
        assert_eq!(shared_spectrum_band(433.92).unwrap().label, "433 MHz ISM");
        // 433 MHz has no high-power neighbour, so desense must not apply there.
        assert!(
            !shared_spectrum_band(433.92)
                .unwrap()
                .adjacent_high_power_service
        );
        assert!(shared_spectrum_band(146.0).is_none());
        assert!(shared_spectrum_band(f64::NAN).is_none());

        // 910.525 MHz is in the ISM band, where other radios set the floor and
        // this model accounts for none of them. Saying nothing would present a
        // lower bound as an estimate.
        let modeled = calculate(&[(24, 100.0)], 6.0);
        assert!(
            modeled
                .warnings
                .iter()
                .any(|warning| warning.contains("902-928 MHz ISM"))
        );

        // A band measurement already contains that traffic, so repeating the
        // caveat over the top of it would be wrong.
        let measurement = MeasuredNoiseFloor {
            frequency_range_hz: Some([902.0e6, 928.0e6]),
            center_frequency_hz: None,
            ..measurement(125_000.0, false)
        };
        let measured = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 6.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::Automatic,
                measurements: std::slice::from_ref(&measurement),
                local: &histogram(&[(24, 100.0)]),
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(
            measured.noise_floor_source,
            NoiseFloorSource::MeasuredOverride
        );
        assert!(
            !measured
                .warnings
                .iter()
                .any(|warning| warning.contains("902-928 MHz ISM"))
        );
    }

    /// A realistic 915 MHz receiver: 125 kHz, 6 dB noise figure, reference
    /// -117.01 dBm. Land cover alone drives the density index.
    fn ism_band(mixture: &[(u8, f64)], config: &AmbientNoiseConfig) -> NoiseFloorExplanation {
        calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 915.0,
                receiver_noise_figure_db: 6.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &histogram(mixture),
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            config,
        )
    }

    #[test]
    fn in_band_occupancy_does_not_inherit_the_p372_frequency_collapse() {
        let config = AmbientNoiseConfig::default();
        let urban = ism_band(&[(24, 100.0)], &config);

        // Density 1.0 at the 12 dB seed: -123.01 + 12 = -111.01 dBm of traffic,
        // which is 10 dB above the P.372 term at the same site. That inversion
        // is the whole point -- device count does not thin out at 900 MHz.
        assert_eq!(urban.shared_band.as_deref(), Some("902-928 MHz ISM"));
        let occupancy = urban.estimated_in_band_occupancy_dbm.unwrap();
        assert!((occupancy - -111.01).abs() < 0.02, "{occupancy}");
        assert!(occupancy > urban.estimated_man_made_noise_dbm.unwrap() + 8.0);

        // Blocking degrades the receiver rather than adding power to the band,
        // so at density 1.0 the full 6 dB lands on the reference.
        assert!((urban.adjacent_band_desense_db - 6.0).abs() < 1e-9);
        assert!((urban.environmental_noise_penalty_db - 9.24).abs() < 0.1);

        // Forest: the same two mechanisms, two orders of magnitude fewer
        // devices, and a floor back down near the receiver's own.
        let forest = ism_band(&[(41, 100.0)], &config);
        assert!(forest.adjacent_band_desense_db < 0.1);
        assert!(forest.environmental_noise_penalty_db < 0.5);
        let spread = urban.modeled_noise_floor_dbm - forest.modeled_noise_floor_dbm;
        assert!(spread > 8.0, "urban-to-forest spread was only {spread} dB");
    }

    #[test]
    fn a_partial_hand_edited_config_keeps_every_default_it_omits() {
        // Exactly the snippet documented under "Tuning the model by hand" in
        // docs/concepts/link-budget-and-noise.md. Hand-editing a network file is
        // the only way to reach these today, so the promise that omitted fields
        // keep their defaults has to hold.
        let config: AmbientNoiseConfig = serde_json::from_str(
            r#"{
                "shared_band_occupancy_db": { "902-928 MHz ISM": 6.0 },
                "adjacent_band_desense_db": 0.0
            }"#,
        )
        .expect("a partial ambient_noise object must deserialize");

        assert_eq!(config.shared_band_occupancy_db["902-928 MHz ISM"], 6.0);
        assert_eq!(config.adjacent_band_desense_db, 0.0);
        assert!(config.shared_band_occupancy_enabled);
        assert_eq!(config.local_radius_m, default_local_radius_m());
        assert_eq!(config.population_blend, default_population_blend());
        assert_eq!(config.landcover_noise_weights, default_noise_weights());

        // A file written before these fields existed must still load.
        let legacy: AmbientNoiseConfig = serde_json::from_str("{}").expect("legacy config");
        assert_eq!(legacy, AmbientNoiseConfig::default());
    }

    #[test]
    fn shared_band_terms_are_configurable_and_can_be_switched_off() {
        let off = AmbientNoiseConfig {
            shared_band_occupancy_enabled: false,
            adjacent_band_desense_db: 0.0,
            ..AmbientNoiseConfig::default()
        };
        let plain = ism_band(&[(24, 100.0)], &off);
        assert!(plain.estimated_in_band_occupancy_dbm.is_none());
        assert_eq!(plain.adjacent_band_desense_db, 0.0);
        assert!(
            plain
                .warnings
                .iter()
                .any(|warning| warning.contains("occupancy modeling is off"))
        );

        // A per-band override replaces that band's seed and leaves others alone.
        let louder = AmbientNoiseConfig {
            shared_band_occupancy_db: [("902-928 MHz ISM".to_owned(), 18.0)].into_iter().collect(),
            ..AmbientNoiseConfig::default()
        };
        let result = ism_band(&[(24, 100.0)], &louder);
        assert_eq!(result.shared_band_occupancy_reference_db, Some(18.0));
        assert!((result.estimated_in_band_occupancy_dbm.unwrap() - -105.01).abs() < 0.02);

        // An unlisted band still falls back to its built-in seed.
        let partial = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 433.9,
                receiver_noise_figure_db: 6.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &histogram(&[(24, 100.0)]),
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &louder,
        );
        assert_eq!(partial.shared_band_occupancy_reference_db, Some(10.0));
        // 433 MHz has no high-power neighbour; desense must stay out of it.
        assert_eq!(partial.adjacent_band_desense_db, 0.0);
    }

    #[test]
    fn population_carries_the_model_where_nlcd_does_not_reach() {
        // A gap in available land cover can leave a site with almost no
        // usable land cover. That is exactly where population is the only
        // signal, and discarding it would drop the site back to the bare
        // receiver and read as quiet.
        let population_only = calculate_with_population(&[(24, 5.0)], 1_000.0, Some(9_000.0));
        assert_eq!(
            population_only.noise_floor_source,
            NoiseFloorSource::Modeled
        );
        assert_eq!(population_only.population_blend, 1.0);
        assert!((population_only.man_made_noise_density_index.unwrap() - 1.0).abs() < 1e-12);
        assert!(population_only.environmental_noise_penalty_db > 10.0);
        assert!(
            population_only
                .warnings
                .iter()
                .any(|warning| warning.contains("population density used alone"))
        );

        // Without population there is nothing left to model and the receiver
        // baseline is the honest answer.
        let nothing = calculate_with_population(&[(24, 5.0)], 1_000.0, None);
        assert_eq!(
            nothing.noise_floor_source,
            NoiseFloorSource::ReceiverFallback
        );
        assert_eq!(nothing.environmental_noise_penalty_db, 0.0);

        // With usable land cover the configured blend still applies.
        let blended = calculate_with_population(&[(41, 1_000.0)], 1_000.0, Some(9_000.0));
        assert_eq!(blended.population_blend, default_population_blend());
        let expected = (1.0 - default_population_blend()) * 0.012 + default_population_blend();
        assert!((blended.man_made_noise_density_index.unwrap() - expected).abs() < 1e-12);
    }

    #[test]
    fn powers_are_added_in_linear_domain() {
        let result = calculate(&[(24, 100.0)], 2.0);
        let expected = power_add_dbm(
            result.receiver_reference_noise_floor_dbm,
            result.estimated_man_made_noise_dbm.unwrap(),
        );
        assert!((result.modeled_noise_floor_dbm - expected).abs() < 1e-12);
        assert!(result.modeled_noise_floor_dbm > result.receiver_reference_noise_floor_dbm);
    }

    fn measurement(bandwidth: f64, white: bool) -> MeasuredNoiseFloor {
        MeasuredNoiseFloor {
            value_dbm: -111.5,
            center_frequency_hz: Some(910_525_000.0),
            frequency_range_hz: None,
            noise_equivalent_bandwidth_hz: bandwidth,
            statistic: NoiseStatistic::Median,
            measured_at: 100,
            duration_seconds: 600.0,
            equipment_configuration_id: "radio-a".to_owned(),
            broadband_white_noise: white,
            notes: String::new(),
        }
    }

    #[test]
    fn compatible_measurement_overrides_but_is_never_power_added() {
        let h = histogram(&[(24, 100.0)]);
        let measurements = [measurement(125_000.0, false)];
        let result = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::Automatic,
                measurements: &measurements,
                local: &h,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 200,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(result.effective_noise_floor_dbm, -111.5);
        assert_eq!(
            result.noise_floor_source,
            NoiseFloorSource::MeasuredOverride
        );
        assert_ne!(
            result.modeled_noise_floor_dbm,
            result.effective_noise_floor_dbm
        );
    }

    #[test]
    fn bandwidth_conversion_requires_explicit_white_noise_classification() {
        let h = histogram(&[(24, 100.0)]);
        for (white, expected_source) in [
            (false, NoiseFloorSource::Modeled),
            (true, NoiseFloorSource::MeasuredOverride),
        ] {
            let measurements = [measurement(62_500.0, white)];
            let result = calculate_noise_floor(
                NoiseFloorInput {
                    receiver_coordinate: None,
                    frequency_mhz: 910.525,
                    receiver_noise_figure_db: 2.0,
                    noise_equivalent_bandwidth_hz: 125_000.0,
                    equipment_configuration_id: "radio-a",
                    mode: NoiseFloorMode::Automatic,
                    measurements: &measurements,
                    local: &h,
                    context: None,
                    population_density_per_km2: None,
                    now_unix_seconds: 200,
                },
                &AmbientNoiseConfig::default(),
            );
            assert_eq!(result.noise_floor_source, expected_source);
            if white {
                assert!(
                    (result.effective_noise_floor_dbm - (-111.5 + 10.0 * 2.0f64.log10())).abs()
                        < 1e-9
                );
            }
        }
    }

    #[test]
    fn exact_channel_measurement_precedes_a_newer_band_measurement() {
        let h = histogram(&[(24, 100.0)]);
        let exact = measurement(125_000.0, false);
        let mut band = exact.clone();
        band.value_dbm = -105.0;
        band.center_frequency_hz = None;
        band.frequency_range_hz = Some([900_000_000.0, 930_000_000.0]);
        band.measured_at = 200;
        let measurements = [band, exact];
        let result = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::Automatic,
                measurements: &measurements,
                local: &h,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 300,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(result.effective_noise_floor_dbm, -111.5);
    }

    #[test]
    fn poor_coverage_falls_back_to_the_receiver_reference() {
        let h = LandCoverAreaHistogram {
            area_by_class_m2: [(24, 89.0)].into_iter().collect(),
            requested_area_m2: 100.0,
        };
        let result = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &h,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(
            result.noise_floor_source,
            NoiseFloorSource::ReceiverFallback
        );
        assert_eq!(
            result.modeled_noise_floor_dbm,
            result.receiver_reference_noise_floor_dbm
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("89.0%"))
        );
    }

    #[test]
    fn population_density_modulates_noise_floor_when_present() {
        let h = histogram(&[(42, 100.0)]); // Evergreen Forest: NLCD weight 0.01
        // Without population
        let baseline = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &h,
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(baseline.population_density_per_km2, None);
        assert_eq!(baseline.population_noise_index, None);

        // With high population density (e.g. 6,000 people/km² -> clamped to 1.0 index)
        // With default population_blend = 0.2, blended density = 0.8 * 0.01 + 0.2 * 1.0 = 0.208
        let with_pop = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: None,
                frequency_mhz: 910.525,
                receiver_noise_figure_db: 2.0,
                noise_equivalent_bandwidth_hz: 125_000.0,
                equipment_configuration_id: "radio-a",
                mode: NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &h,
                context: None,
                population_density_per_km2: Some(6_000.0),
                now_unix_seconds: 0,
            },
            &AmbientNoiseConfig::default(),
        );
        assert_eq!(with_pop.population_density_per_km2, Some(6_000.0));
        assert_eq!(with_pop.population_noise_index, Some(1.0));
        assert_eq!(with_pop.population_blend, 0.2);
        assert!((with_pop.man_made_noise_density_index.unwrap() - 0.208).abs() < 1e-6);
        assert!(with_pop.modeled_noise_floor_dbm > baseline.modeled_noise_floor_dbm);
    }
}
