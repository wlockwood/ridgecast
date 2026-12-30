//! Application-wide propagation-model selection, dispatch, and provenance.
//!
//! Keeping dispatch here is intentional: propagation is evaluated by several
//! background workers as well as by UI diagnostics. Jobs capture their settings
//! before preparation and pass that snapshot through the kernels, so changing
//! application defaults cannot mix models within one calculation. Compatibility
//! entry points capture the current defaults once per invocation.
//!
//! Every result carries a [`PredictionProvenance`] so the interface can state
//! which model actually produced a number.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

thread_local! {
    static JOB_SETTINGS: RefCell<Option<PropagationSettings>> = const { RefCell::new(None) };
}

/// Installs an immutable job snapshot for legacy helpers on this worker. Rayon
/// kernel dispatch still receives explicit settings because worker locals do
/// not propagate across thread-pool boundaries.
pub struct SettingsSnapshotGuard(Option<PropagationSettings>);

impl Drop for SettingsSnapshotGuard {
    fn drop(&mut self) {
        JOB_SETTINGS.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// Pins `settings` as this thread's effective settings until the returned guard drops, so
/// [`settings`] and [`active_model`] ignore later [`configure`] calls. Guards nest: dropping
/// restores whatever snapshot (or none) was installed before.
pub fn enter_settings_snapshot(settings: PropagationSettings) -> SettingsSnapshotGuard {
    SettingsSnapshotGuard(JOB_SETTINGS.with(|slot| slot.replace(Some(settings))))
}

/// Radio climate. The discriminants are the numeric codes the ITM kernel expects (1..=7) and
/// are passed through by `ItmSettings::bridge_inputs`, so they must not be renumbered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItmClimate {
    Equatorial = 1,
    ContinentalSubtropical = 2,
    MaritimeSubtropical = 3,
    Desert = 4,
    #[default]
    ContinentalTemperate = 5,
    MaritimeTemperateLand = 6,
    MaritimeTemperateSea = 7,
}

impl ItmClimate {
    pub const ALL: [Self; 7] = [
        Self::Equatorial,
        Self::ContinentalSubtropical,
        Self::MaritimeSubtropical,
        Self::Desert,
        Self::ContinentalTemperate,
        Self::MaritimeTemperateLand,
        Self::MaritimeTemperateSea,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Equatorial => "Equatorial",
            Self::ContinentalSubtropical => "Continental subtropical",
            Self::MaritimeSubtropical => "Maritime subtropical",
            Self::Desert => "Desert",
            Self::ContinentalTemperate => "Continental temperate",
            Self::MaritimeTemperateLand => "Maritime temperate over land",
            Self::MaritimeTemperateSea => "Maritime temperate over sea",
        }
    }
}

/// Antenna polarization. Discriminants are the kernel's codes (0 horizontal, 1 vertical).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItmPolarization {
    Horizontal = 0,
    #[default]
    Vertical = 1,
}

/// Inputs to the bundled point_to_point kernel (mdvar=12). Percentages specify
/// loss non-exceedance, not measured availability or graph success probability.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ItmSettings {
    pub dielectric_constant: f64,
    pub conductivity_s_per_m: f64,
    pub surface_refractivity_n: f64,
    pub climate: ItmClimate,
    pub polarization: ItmPolarization,
    pub confidence_percent: f64,
    pub reliability_percent: f64,
}

impl Default for ItmSettings {
    fn default() -> Self {
        Self {
            dielectric_constant: 15.0,
            conductivity_s_per_m: 0.005,
            surface_refractivity_n: 301.0,
            climate: ItmClimate::default(),
            polarization: ItmPolarization::default(),
            confidence_percent: 50.0,
            reliability_percent: 50.0,
        }
    }
}

impl ItmSettings {
    /// Rejects values the bundled kernel cannot take. Confidence and reliability are limited to
    /// 1..99 because that is the kernel's contract, not a modelling choice.
    pub fn validate(&self) -> Result<(), String> {
        if !self.dielectric_constant.is_finite() || self.dielectric_constant <= 1.0 {
            return Err(
                "ITM relative dielectric constant must be finite and greater than 1".into(),
            );
        }
        if !self.conductivity_s_per_m.is_finite() || self.conductivity_s_per_m <= 0.0 {
            return Err("ITM conductivity must be finite and greater than 0 S/m".into());
        }
        if !(250.0..=400.0).contains(&self.surface_refractivity_n) {
            return Err("ITM surface refractivity must be within 250..400 N-units".into());
        }
        if !(1.0..=99.0).contains(&self.confidence_percent)
            || !(1.0..=99.0).contains(&self.reliability_percent)
        {
            return Err("ITM confidence and reliability must each be within 1..99 percent (bundled point_to_point contract)".into());
        }
        Ok(())
    }

    /// True when these are exactly the original fixed median environment. The GPU shader and the
    /// optimistic pruning bounds were only validated for that environment.
    pub fn is_legacy(&self) -> bool {
        self == &Self::default()
    }

    /// Kernel inputs; percentages become 0..1 fractions.
    pub fn bridge_inputs(&self) -> crate::engine::itm::ffi::ItmInputs {
        crate::engine::itm::ffi::ItmInputs {
            dielectric_constant: self.dielectric_constant,
            conductivity_s_per_m: self.conductivity_s_per_m,
            surface_refractivity_n: self.surface_refractivity_n,
            climate: self.climate as i32,
            polarization: self.polarization as i32,
            confidence: self.confidence_percent / 100.0,
            reliability: self.reliability_percent / 100.0,
        }
    }
}

/// Deserializes and validates, so a hand-edited file with an out-of-range environment fails to
/// load instead of reaching the kernel.
fn deserialize_itm_settings<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<ItmSettings, D::Error> {
    let value = <ItmSettings as serde::Deserialize>::deserialize(d)?;
    value.validate().map_err(serde::de::Error::custom)?;
    Ok(value)
}

// Lock-free mirrors of the active settings for hot paths. `ACTIVE_MODEL` holds the
// `PropagationModel` discriminant (decoded in `active_model`); `P1812_TIME_BITS` is an f64 as bits.
static ACTIVE_MODEL: AtomicU8 = AtomicU8::new(0);
static P1812_TIME_BITS: AtomicU64 = AtomicU64::new(50.0_f64.to_bits());

#[derive(
    Clone, Copy, Debug, Default, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PropagationModel {
    #[default]
    ItmLongleyRice,
    ItuRP1812,
    #[serde(rename = "itu_r_p1812_7_outdoor")]
    ItuRP1812Complete,
}

#[derive(
    Clone, Copy, Debug, Default, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DsmSource {
    /// Broadest U.S. coverage and the preferred default.
    #[default]
    Usgs3dep,
    /// Useful for coastal/topobathymetric projects that are not in 3DEP.
    NoaaDigitalCoast,
}

impl DsmSource {
    pub const ALL: [Self; 2] = [Self::Usgs3dep, Self::NoaaDigitalCoast];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Usgs3dep => "USGS 3DEP LiDAR (recommended)",
            Self::NoaaDigitalCoast => "NOAA Digital Coast LiDAR",
        }
    }

    /// Stable identifier used in cache keys and provenance. Unlike `label` this
    /// must not change for cosmetic reasons.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Usgs3dep => "usgs_3dep",
            Self::NoaaDigitalCoast => "noaa_digital_coast",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Usgs3dep => {
                "Automatically selects overlapping public USGS 3DEP EPT acquisitions. Best default for inland and nationwide U.S. work."
            }
            Self::NoaaDigitalCoast => {
                "Automatically selects overlapping NOAA coastal EPT acquisitions. Coverage is concentrated near U.S. coasts and may include topobathymetric surveys."
            }
        }
    }
}

/// Which engine produced a displayed number.
#[derive(
    Clone, Copy, Debug, Default, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PredictionMethod {
    #[default]
    ItmLongleyRice,
    ItuRP1812,
    #[serde(rename = "itu_r_p1812_7_outdoor")]
    ItuRP1812Complete,
}

impl PredictionMethod {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ItmLongleyRice => "ITM / Longley-Rice",
            Self::ItuRP1812 => "Terrain diffraction (P.1812-inspired)",
            Self::ItuRP1812Complete => "P.1812-7 outdoor (ITU troposcatter correction)",
        }
    }
}

/// Identifies the model that produced a persisted link result.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PredictionProvenance {
    /// Number of vertices filled from the session building scenario.
    #[serde(skip)]
    pub building_samples: usize,
    pub method: PredictionMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub itm: Option<ItmSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p1812_complete: Option<crate::engine::p1812_complete::P1812Settings>,
    /// At least one path sample used the mixed GLO-30/GEDTM30 estimate.
    pub modeled_global_obstruction_used: bool,
    /// At least one eligible GEDTM30 sample had no usable paired surface.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub modeled_global_obstruction_missing: bool,
    /// GLO-30 already represented the surface, so extra clutter was omitted.
    pub glo_surface_clutter_suppressed: bool,
}

impl PredictionProvenance {
    /// Reads [`settings`] (this thread's snapshot if one is installed, else the application
    /// defaults). Code holding an explicit job snapshot should use `with_settings`.
    pub fn new(method: PredictionMethod) -> Self {
        Self {
            method,
            itm: (method == PredictionMethod::ItmLongleyRice).then(|| settings().itm),
            p1812_complete: (method == PredictionMethod::ItuRP1812Complete)
                .then(|| settings().p1812_complete)
                .flatten(),
            building_samples: 0,
            modeled_global_obstruction_used: false,
            modeled_global_obstruction_missing: false,
            glo_surface_clutter_suppressed: false,
        }
    }

    pub fn with_settings(method: PredictionMethod, settings: &PropagationSettings) -> Self {
        Self {
            method,
            itm: (method == PredictionMethod::ItmLongleyRice).then(|| settings.itm.clone()),
            p1812_complete: (method == PredictionMethod::ItuRP1812Complete)
                .then(|| settings.p1812_complete.clone())
                .flatten(),
            building_samples: 0,
            modeled_global_obstruction_used: false,
            modeled_global_obstruction_missing: false,
            glo_surface_clutter_suppressed: false,
        }
    }

    /// Short UI label. Default ITM settings show only the method name; non-default ITM or
    /// complete P.1812 settings append the percentiles that shaped the number.
    pub fn badge(&self) -> String {
        let mut badge = self.model_badge();
        if self.building_samples > 0 {
            badge.push_str(&format!(
                " · {} OSM building samples",
                self.building_samples
            ));
        }
        if self.modeled_global_obstruction_used {
            badge.push_str("; modeled global obstruction");
        }
        if self.modeled_global_obstruction_missing {
            badge.push_str("; modeled clutter inputs missing");
        }
        if self.glo_surface_clutter_suppressed {
            badge.push_str("; GLO surface clutter suppressed");
        }
        badge
    }

    fn model_badge(&self) -> String {
        if let Some(p1812) = &self.p1812_complete {
            return format!(
                "{} ({}% time, {}% locations; {})",
                self.method.label(),
                p1812.time_percent,
                p1812.location_percent,
                p1812.revision
            );
        }
        if let Some(itm) = &self.itm
            && !itm.is_legacy()
        {
            return format!(
                "{} ({}% statistical confidence, {}% reliability; {} / {:?})",
                self.method.label(),
                itm.confidence_percent,
                itm.reliability_percent,
                itm.climate.label(),
                itm.polarization
            );
        }
        self.method.label().to_string()
    }
}

impl PropagationModel {
    pub const ALL: [Self; 3] = [
        Self::ItmLongleyRice,
        Self::ItuRP1812,
        Self::ItuRP1812Complete,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::ItmLongleyRice => "ITM / Longley-Rice",
            Self::ItuRP1812 => "Terrain diffraction (P.1812-inspired)",
            Self::ItuRP1812Complete => "P.1812-7 outdoor (ITU troposcatter correction)",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::ItmLongleyRice => {
                "Longley-Rice terrain propagation with optional LiDAR obstruction surfaces and categorical land cover."
            }
            Self::ItuRP1812 => {
                "Free-space plus dominant-edge terrain diffraction over an effective Earth; not a complete ITU-R P.1812 implementation."
            }
            Self::ItuRP1812Complete => {
                "Complete outdoor P.1812-7 CPU method with ITU-advised troposcatter correction; requires explicit DN/N0, climate zone, endpoint geography and representative clutter."
            }
        }
    }

    /// Currently the identity; dispatch matches on this so a model could be evaluated by a
    /// different one for coverage without touching every call site.
    pub const fn coverage_model(self) -> Self {
        self
    }

    pub const fn profile_method(self) -> PredictionMethod {
        match self {
            Self::ItmLongleyRice => PredictionMethod::ItmLongleyRice,
            Self::ItuRP1812 => PredictionMethod::ItuRP1812,
            Self::ItuRP1812Complete => PredictionMethod::ItuRP1812Complete,
        }
    }
}

/// Versioned interpretation of LiDAR ground evidence. Changing this affects
/// predictions, but the same stored surface can answer both policies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundPolicy {
    #[default]
    ConservativeV1,
    LegacyMinimumReturnV1,
}

impl GroundPolicy {
    pub const ALL: [Self; 2] = [Self::ConservativeV1, Self::LegacyMinimumReturnV1];

    /// Old explicit itm_dsm objects preserve their previous numeric behavior.
    pub const fn legacy() -> Self {
        Self::LegacyMinimumReturnV1
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ConservativeV1 => "Conservative v1 (recommended)",
            Self::LegacyMinimumReturnV1 => "Legacy minimum return v1",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::ConservativeV1 => {
                "Use LiDAR where it identifies ground nearby. If only a roof is detected, other sources or fallback estimates may be used instead of treating the roof as ground."
            }
            Self::LegacyMinimumReturnV1 => {
                "Estimate ground from the lowest detected point when ground is unclassified. A roof may be treated as ground, giving zero obstruction height."
            }
        }
    }
}

/// Optional LiDAR-derived obstruction overlays for the fast ITM profile model.
///
/// These are deliberately independent switches. With both off, ITM is byte-for-
/// byte compatible with the legacy DEM + categorical-clutter path. A surface
/// model is converted to an above-ground height (`DSM - DTM`) before it is
/// added to RidgeCast's DEM; raw DSM elevations are never mixed with the DEM.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ItmDsmSettings {
    pub local_surfaces: Vec<crate::engine::local_raster::LocalSurfacePair>,
    /// Replace categorical clutter inside the bounded, four-connected NLCD
    /// component containing each node.
    pub land_cover_blobs: bool,
    /// Replace categorical clutter in a narrow point-to-point corridor for
    /// node pairs that have already passed the free-space reachability gate.
    pub link_corridors: bool,
    /// Optional coarse estimate from a global surface and modeled ground.
    pub coarse_global_obstruction: bool,
    pub dsm_source: DsmSource,
    /// Executable catalog source or the automatic regional-first policy.
    /// Missing fields in old settings retain their native provider selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_source_id: Option<String>,
    /// Ordered transport overrides; absent values inherit the editable source catalog.
    #[serde(
        default,
        skip_serializing_if = "crate::engine::lidar::mirrors::MirrorPreferences::is_inherited"
    )]
    pub source_mirrors: crate::engine::lidar::mirrors::MirrorPreferences,
    /// Hard spatial bound for a node's connected land-cover component.
    pub blob_max_range_m: f64,
    /// Half-width on either side of a link center line.
    pub link_half_width_m: f64,
    /// Additional context around the envelope of a node's land-cover blob.
    /// The LiDAR crop is a regular rectangle expanded by this distance; link
    /// corridors use only `link_half_width_m`.
    pub surface_context_m: f64,
    pub dsm_resolution_m: f64,
    // A missing field means the file predates the policy, so it keeps the old behavior; new
    // settings (`Default`) use the conservative policy.
    #[serde(default = "GroundPolicy::legacy")]
    pub ground_policy: GroundPolicy,
}

impl Default for ItmDsmSettings {
    fn default() -> Self {
        Self {
            local_surfaces: Vec::new(),
            land_cover_blobs: false,
            link_corridors: false,
            coarse_global_obstruction: false,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID.into()),
            source_mirrors: Default::default(),
            blob_max_range_m: 1_000.0,
            link_half_width_m: 3.0,
            surface_context_m: 250.0,
            dsm_resolution_m: 1.0,
            ground_policy: GroundPolicy::ConservativeV1,
        }
    }
}

impl ItmDsmSettings {
    pub fn enabled(&self) -> bool {
        self.land_cover_blobs || self.link_corridors
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PropagationSettings {
    /// Session-only input to point studies. Never installed as a global
    /// network setting or passed into persistent link and coverage caches.
    #[serde(skip)]
    pub point_buildings: Option<std::sync::Arc<super::buildings::Surface>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p1812_complete: Option<crate::engine::p1812_complete::P1812Settings>,
    pub model: PropagationModel,
    /// Percentage of time for which the P.1812 basic transmission loss is not
    /// exceeded. Fifty percent preserves a median-planning comparison to ITM.
    pub p1812_time_percent: f64,
    pub itm_dsm: ItmDsmSettings,
    #[serde(deserialize_with = "deserialize_itm_settings")]
    pub itm: ItmSettings,
}

impl Default for PropagationSettings {
    fn default() -> Self {
        Self {
            point_buildings: None,
            p1812_complete: None,
            model: PropagationModel::ItmLongleyRice,
            p1812_time_percent: 50.0,
            itm_dsm: ItmDsmSettings::default(),
            itm: ItmSettings::default(),
        }
    }
}

impl PropagationSettings {
    /// Compares the active model and the settings it uses on the synthetic bare-earth fixture.
    pub fn matches_bare_earth_calibration(&self, measured: &Self) -> bool {
        self.model == measured.model
            && match self.model {
                PropagationModel::ItmLongleyRice => self.itm == measured.itm,
                PropagationModel::ItuRP1812 => {
                    self.p1812_time_percent == measured.p1812_time_percent
                }
                PropagationModel::ItuRP1812Complete => {
                    self.p1812_complete == measured.p1812_complete
                }
            }
    }

    pub fn complete_p1812_readiness(&self) -> Result<(), String> {
        self.p1812_complete
            .as_ref()
            .ok_or_else(|| "Configure DN, N0, and a radio-climatic zone.".to_owned())?
            .validate()
    }

    /// Preserves incomplete saved inputs as a repair draft while choosing a usable desktop model.
    pub fn restored_for_desktop(mut self) -> (Self, bool) {
        let recovery = self.model == PropagationModel::ItuRP1812Complete
            && self.complete_p1812_readiness().is_err();
        if recovery {
            self.model = PropagationModel::ItmLongleyRice;
        }
        (self.normalized(), recovery)
    }

    /// The shader and existing optimistic bounds have been checked only for
    /// the legacy median environment. Unknown bounds must never prune links.
    pub fn supports_gpu(&self) -> bool {
        self.model == PropagationModel::ItmLongleyRice && self.itm.is_legacy()
    }

    /// Whether the free-space-loss reachability gate may skip a pair as an optimistic bound.
    /// Complete P.1812 is excluded because no bound has been checked for it.
    pub fn supports_optimistic_fspl_gate(&self) -> bool {
        self.model == PropagationModel::ItuRP1812
            || (self.model == PropagationModel::ItmLongleyRice && self.itm.is_legacy())
    }

    pub fn uses_legacy_clutter_penalty(&self) -> bool {
        self.model == PropagationModel::ItmLongleyRice
    }

    /// Clamps the spatial/resolution knobs to bounds that keep LiDAR work tractable and pins
    /// the P.1812 time percentage to 50.
    pub fn normalized(mut self) -> Self {
        // The native terrain kernel currently implements the median P.1812
        // path. Persist the field for configuration compatibility, but do not
        // imply a time-variability calculation that is not implemented.
        self.p1812_time_percent = 50.0;
        match self.itm_dsm.catalog_source_id.as_deref() {
            Some("usgs-3dep-ept") => {
                self.itm_dsm.dsm_source = DsmSource::Usgs3dep;
                self.itm_dsm.catalog_source_id = None;
            }
            Some("noaa-coastal-ept") => {
                self.itm_dsm.dsm_source = DsmSource::NoaaDigitalCoast;
                self.itm_dsm.catalog_source_id = None;
            }
            _ => {}
        }
        self.itm_dsm.blob_max_range_m = self.itm_dsm.blob_max_range_m.clamp(30.0, 1_000.0);
        self.itm_dsm.link_half_width_m = self.itm_dsm.link_half_width_m.clamp(1.0, 25.0);
        self.itm_dsm.surface_context_m = self.itm_dsm.surface_context_m.clamp(25.0, 500.0);
        self.itm_dsm.dsm_resolution_m = self.itm_dsm.dsm_resolution_m.clamp(0.5, 5.0);
        self
    }
}

#[cfg(test)]
mod desktop_settings_tests {
    use super::*;

    #[test]
    fn desktop_restores_an_old_incomplete_model_as_a_repairable_draft() {
        let draft = crate::engine::p1812_complete::P1812Settings {
            delta_n_n_per_km: Some(45.0),
            ..Default::default()
        };
        let (settings, recovery) = PropagationSettings {
            model: PropagationModel::ItuRP1812Complete,
            p1812_complete: Some(draft.clone()),
            ..Default::default()
        }
        .restored_for_desktop();
        assert!(recovery);
        assert_eq!(settings.model, PropagationModel::ItmLongleyRice);
        assert_eq!(settings.p1812_complete, Some(draft));
        assert!(
            settings
                .complete_p1812_readiness()
                .unwrap_err()
                .contains("N0")
        );
    }
}

fn active_lock() -> &'static RwLock<PropagationSettings> {
    static ACTIVE: OnceLock<RwLock<PropagationSettings>> = OnceLock::new();
    ACTIVE.get_or_init(|| RwLock::new(PropagationSettings::default()))
}

/// Replaces the application-wide defaults (normalized first). Running jobs are unaffected
/// because they hold their own snapshots.
pub fn configure(settings: PropagationSettings) {
    let settings = settings.normalized();
    *active_lock().write().unwrap_or_else(|e| e.into_inner()) = settings.clone();
    ACTIVE_MODEL.store(settings.model as u8, Ordering::Release);
    P1812_TIME_BITS.store(settings.p1812_time_percent.to_bits(), Ordering::Release);
}

/// Effective settings for this thread: its installed snapshot if any, else a clone of the
/// application defaults.
pub fn settings() -> PropagationSettings {
    if let Some(snapshot) = JOB_SETTINGS.with(|slot| slot.borrow().clone()) {
        return snapshot;
    }
    active_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn active_model() -> PropagationModel {
    if let Some(model) = JOB_SETTINGS.with(|slot| slot.borrow().as_ref().map(|value| value.model)) {
        return model;
    }
    match ACTIVE_MODEL.load(Ordering::Acquire) {
        1 => PropagationModel::ItuRP1812,
        2 => PropagationModel::ItuRP1812Complete,
        _ => PropagationModel::ItmLongleyRice,
    }
}

pub fn p1812_time_percent() -> f64 {
    f64::from_bits(P1812_TIME_BITS.load(Ordering::Acquire))
}

pub fn uses_legacy_clutter_penalty() -> bool {
    settings().uses_legacy_clutter_penalty()
}

#[derive(Clone, Copy, Debug)]
pub struct ProfileResult {
    /// Basic transmission loss in dB; NaN means the model could not produce a value.
    pub path_loss_db: f64,
    pub confidence: f64,
    /// Which profile model ran. Callers turn this into a full
    /// [`PredictionProvenance`]; a displayed result without one is a bug.
    pub method: PredictionMethod,
}

/// Physical terminal inputs kept separate from the legacy ITM convention.
/// ITM receives effective height above the clutter-topped profile, while the
/// terrain-diffraction approximation receives actual height above bare ground.
#[derive(Clone, Copy, Debug)]
pub struct TerminalContext<'a> {
    /// Profile geometry runs from sample zero outward; true means the receiving terminal is sample zero.
    pub receiver_at_start: bool,
    pub endpoints: Option<[(f64, f64); 2]>,
    pub clutter_profile: Option<&'a [f64]>,
    pub tx_height_agl_m: f64,
    pub rx_height_agl_m: f64,
    pub tx_clutter_m: f64,
    pub rx_clutter_m: f64,
}

/// Calculates path loss with the application-wide model.
pub fn calculate_path_loss(
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
) -> ProfileResult {
    calculate_path_loss_with_settings(
        &settings(),
        freq_mhz,
        tx_height_m,
        rx_height_m,
        step_m,
        profile,
    )
}

/// Calculates a profile using the job's captured settings throughout dispatch.
pub fn calculate_path_loss_with_settings(
    settings: &PropagationSettings,
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
) -> ProfileResult {
    let model = settings.model;
    match model.coverage_model() {
        PropagationModel::ItmLongleyRice => {
            let result = crate::engine::itm::ffi::calculate_path_loss_configured(
                freq_mhz,
                tx_height_m,
                rx_height_m,
                step_m,
                profile,
                &settings.itm.bridge_inputs(),
            );
            ProfileResult {
                path_loss_db: result.path_loss_db,
                confidence: result.confidence,
                method: PredictionMethod::ItmLongleyRice,
            }
        }
        PropagationModel::ItuRP1812 => {
            let result = crate::engine::p1812::calculate_path_loss(
                freq_mhz,
                tx_height_m,
                rx_height_m,
                step_m,
                profile,
                settings.p1812_time_percent,
            );
            ProfileResult {
                method: model.profile_method(),
                ..result
            }
        }
        // Complete P.1812 needs endpoints and clutter, which this plain-profile entry point
        // lacks; callers must use the terminal-clutter variant. NaN marks "no prediction".
        PropagationModel::ItuRP1812Complete => ProfileResult {
            path_loss_db: f64::NAN,
            confidence: 0.0,
            method: PredictionMethod::ItuRP1812Complete,
        },
    }
}

/// Dispatch variant for a profile that contains representative land-cover
/// heights. `tx_height_m` and `rx_height_m` follow the legacy ITM convention
/// and are heights above the clutter-topped endpoint. `terminals` preserves
/// physical AGL heights for the terrain model without reversing a legacy clamp.
pub fn calculate_path_loss_with_terminal_clutter(
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
    terminals: TerminalContext<'_>,
) -> ProfileResult {
    calculate_path_loss_with_terminal_clutter_and_settings(
        &settings(),
        freq_mhz,
        tx_height_m,
        rx_height_m,
        step_m,
        profile,
        terminals,
    )
}

/// Terminal-aware dispatch bound to one immutable calculation's settings.
pub fn calculate_path_loss_with_terminal_clutter_and_settings(
    settings: &PropagationSettings,
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
    terminals: TerminalContext<'_>,
) -> ProfileResult {
    let model = settings.model;
    match model.coverage_model() {
        PropagationModel::ItmLongleyRice => calculate_path_loss_with_settings(
            settings,
            freq_mhz,
            tx_height_m,
            rx_height_m,
            step_m,
            profile,
        ),
        PropagationModel::ItuRP1812 => {
            let result = crate::engine::p1812::calculate_path_loss_with_terminal_clutter(
                freq_mhz,
                terminals.tx_height_agl_m,
                terminals.rx_height_agl_m,
                step_m,
                profile,
                (terminals.tx_clutter_m, terminals.rx_clutter_m),
                settings.p1812_time_percent,
            );
            ProfileResult {
                method: model.profile_method(),
                ..result
            }
        }
        PropagationModel::ItuRP1812Complete => {
            let prediction = (|| {
                let inputs = settings
                    .p1812_complete
                    .as_ref()
                    .ok_or("Complete P.1812 environment is missing")?;
                let mut directional_inputs = inputs.clone();
                if !step_m.is_finite() || step_m <= 0.0 {
                    return Err("Invalid complete P.1812 step".into());
                }
                let distances: Vec<f64> = (0..profile.len())
                    .map(|i| i as f64 * step_m / 1000.0)
                    .collect();
                let mut endpoints = terminals
                    .endpoints
                    .ok_or("Complete P.1812 endpoint coordinates are missing")?;
                let clutter = terminals
                    .clutter_profile
                    .ok_or("Complete P.1812 representative clutter is missing")?;
                // P.1812 wants the transmitter at distance zero. When the profile starts at
                // the receiver, reverse the profiles, endpoints, heights and the per-terminal
                // coast distances so they stay attached to the right terminal.
                let (reverse_ground, reverse_clutter);
                let (ground, clutter, tx_height, rx_height) = if terminals.receiver_at_start {
                    std::mem::swap(
                        &mut directional_inputs.coast_distance_tx_km,
                        &mut directional_inputs.coast_distance_rx_km,
                    );
                    endpoints.swap(0, 1);
                    reverse_ground = profile.iter().rev().copied().collect::<Vec<_>>();
                    reverse_clutter = clutter.iter().rev().copied().collect::<Vec<_>>();
                    (
                        reverse_ground.as_slice(),
                        reverse_clutter.as_slice(),
                        terminals.rx_height_agl_m,
                        terminals.tx_height_agl_m,
                    )
                } else {
                    (
                        profile,
                        clutter,
                        terminals.tx_height_agl_m,
                        terminals.rx_height_agl_m,
                    )
                };
                crate::engine::p1812_complete::calculate(
                    crate::engine::p1812_complete::PathInputs {
                        frequency_mhz: freq_mhz,
                        endpoints,
                        tx_height_agl_m: tx_height,
                        rx_height_agl_m: rx_height,
                        distances_km: &distances,
                        bare_earth_m: ground,
                        clutter_m: clutter,
                        radio_zones: None,
                    },
                    &directional_inputs,
                )
            })();
            // Any error (missing environment, bad step, kernel failure) becomes NaN loss.
            let confidence = if prediction.is_ok() { 1.0 } else { 0.0 };
            ProfileResult {
                path_loss_db: prediction.unwrap_or(f64::NAN),
                confidence,
                method: PredictionMethod::ItuRP1812Complete,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn link_badge_reports_missing_samples_even_when_the_estimate_was_used() {
        let mut provenance: super::PredictionProvenance = serde_json::from_str(r#"{}"#).unwrap();
        assert!(!provenance.modeled_global_obstruction_missing);
        provenance.modeled_global_obstruction_used = true;
        provenance.modeled_global_obstruction_missing = true;
        let badge = provenance.badge();
        assert!(badge.contains("modeled global obstruction"));
        assert!(badge.contains("modeled clutter inputs missing"));
    }

    use super::*;

    #[test]
    fn complete_receive_path_reverses_explicit_terminal_coast_distances() {
        use crate::engine::p1812_complete::{P1812Settings, RadioClimaticZone};
        let inputs = P1812Settings {
            delta_n_n_per_km: Some(50.0),
            sea_level_refractivity_n: Some(320.0),
            radio_climatic_zone: Some(RadioClimaticZone::Sea),
            time_percent: 1.0,
            coast_distance_tx_km: Some(0.0),
            coast_distance_rx_km: Some(300.0),
            ..Default::default()
        };
        let settings = PropagationSettings {
            model: PropagationModel::ItuRP1812Complete,
            p1812_complete: Some(inputs.clone()),
            ..Default::default()
        };
        let ground = vec![0.0; 301];
        let clutter = vec![0.0; 301];
        let actual = calculate_path_loss_with_terminal_clutter_and_settings(
            &settings,
            1000.0,
            100.0,
            2.0,
            1000.0,
            &ground,
            TerminalContext {
                receiver_at_start: true,
                endpoints: Some([(40.0, -100.0), (42.7, -100.0)]),
                clutter_profile: Some(&clutter),
                tx_height_agl_m: 100.0,
                rx_height_agl_m: 2.0,
                tx_clutter_m: 0.0,
                rx_clutter_m: 0.0,
            },
        )
        .path_loss_db;
        let distances: Vec<_> = (0..301).map(f64::from).collect();
        let reverse = || crate::engine::p1812_complete::PathInputs {
            frequency_mhz: 1000.0,
            endpoints: [(42.7, -100.0), (40.0, -100.0)],
            tx_height_agl_m: 2.0,
            rx_height_agl_m: 100.0,
            distances_km: &distances,
            bare_earth_m: &ground,
            clutter_m: &clutter,
            radio_zones: None,
        };
        let wrong = crate::engine::p1812_complete::calculate(reverse(), &inputs).unwrap();
        let mut corrected = inputs;
        std::mem::swap(
            &mut corrected.coast_distance_tx_km,
            &mut corrected.coast_distance_rx_km,
        );
        let expected = crate::engine::p1812_complete::calculate(reverse(), &corrected).unwrap();
        assert!((actual - expected).abs() < 1e-9);
        assert!(
            (wrong - expected).abs() > 0.01,
            "fixture must distinguish terminal coast distances: {wrong} vs {expected}"
        );
        assert!(!settings.supports_gpu());
        assert!(!settings.supports_optimistic_fspl_gate());
        let restored: PropagationSettings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored, settings);
        assert_eq!(
            serde_json::to_value(PropagationModel::ItuRP1812).unwrap(),
            "itu_r_p1812"
        );
    }

    #[test]
    fn old_settings_keep_exact_itm_preset_and_invalid_environment_is_rejected() {
        let old: PropagationSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.itm, ItmSettings::default());
        for invalid in [
            serde_json::json!({"dielectric_constant":1.0}),
            serde_json::json!({"conductivity_s_per_m":0.0}),
            serde_json::json!({"surface_refractivity_n":249.0}),
            serde_json::json!({"confidence_percent":0.0}),
            serde_json::json!({"reliability_percent":100.0}),
        ] {
            assert!(
                serde_json::from_value::<PropagationSettings>(serde_json::json!({"itm":invalid}))
                    .is_err()
            );
        }
    }

    #[test]
    fn nonlegacy_settings_disable_unproven_bounds_and_gpu() {
        let mut settings = PropagationSettings::default();
        assert!(settings.supports_gpu() && settings.supports_optimistic_fspl_gate());
        settings.itm.reliability_percent = 90.0;
        assert!(!settings.supports_gpu() && !settings.supports_optimistic_fspl_gate());
        settings.itm = ItmSettings::default();
        settings.itm.polarization = ItmPolarization::Horizontal;
        assert!(!settings.supports_gpu() && !settings.supports_optimistic_fspl_gate());
    }

    #[test]
    fn explicit_job_snapshot_survives_different_active_settings() {
        let profile = vec![100.0; 101];
        let mut snapshot = PropagationSettings::default();
        snapshot.itm.confidence_percent = 90.0;
        let expected =
            calculate_path_loss_with_settings(&snapshot, 900.0, 30.0, 2.0, 100.0, &profile)
                .path_loss_db;
        let guard = enter_settings_snapshot(snapshot.clone());
        assert_eq!(settings(), snapshot);
        assert_eq!(
            calculate_path_loss(900.0, 30.0, 2.0, 100.0, &profile).path_loss_db,
            expected
        );
        drop(guard);
    }

    #[test]
    fn itm_environment_and_percentiles_survive_settings_roundtrip() {
        let source = serde_json::json!({"itm": {
            "dielectric_constant": 80.0, "conductivity_s_per_m": 5.0,
            "surface_refractivity_n": 320.0, "climate": "maritime_temperate_sea",
            "polarization": "horizontal", "confidence_percent": 90.0,
            "reliability_percent": 95.0
        }});
        let settings: PropagationSettings = serde_json::from_value(source.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(settings).unwrap()["itm"],
            source["itm"]
        );
    }

    #[test]
    fn lidar_source_defaults_are_automatic_and_legacy_selections_are_preserved() {
        assert_eq!(
            ItmDsmSettings::default().catalog_source_id.as_deref(),
            Some("automatic-regional-first")
        );
        let legacy: ItmDsmSettings =
            serde_json::from_str(r#"{"dsm_source":"noaa_digital_coast"}"#).unwrap();
        assert!(legacy.catalog_source_id.is_none());
        assert_eq!(legacy.dsm_source, DsmSource::NoaaDigitalCoast);
        let explicit: ItmDsmSettings =
            serde_json::from_str(r#"{"catalog_source_id":"wa-dnr-pointcloud"}"#).unwrap();
        assert_eq!(
            explicit.catalog_source_id.as_deref(),
            Some("wa-dnr-pointcloud")
        );
    }

    #[test]
    fn ground_policy_old_explicit_objects_preserve_legacy_but_absent_objects_stay_disabled() {
        let old: PropagationSettings = serde_json::from_value(serde_json::json!({
            "itm_dsm": { "link_corridors": true }
        }))
        .unwrap();
        assert_eq!(
            old.itm_dsm.ground_policy,
            GroundPolicy::LegacyMinimumReturnV1
        );
        assert!(old.itm_dsm.link_corridors);
        let old_disabled: PropagationSettings =
            serde_json::from_value(serde_json::json!({"itm_dsm": {}})).unwrap();
        assert_eq!(
            old_disabled.itm_dsm.ground_policy,
            GroundPolicy::LegacyMinimumReturnV1
        );
        assert!(!old_disabled.itm_dsm.enabled());
        let absent: PropagationSettings = serde_json::from_str("{}").unwrap();
        assert!(!absent.itm_dsm.enabled());
        assert_eq!(absent.itm_dsm.ground_policy, GroundPolicy::ConservativeV1);
        for policy in GroundPolicy::ALL {
            let mut settings = old.clone();
            settings.itm_dsm.ground_policy = policy;
            let saved = serde_json::to_string(&settings).unwrap();
            assert_eq!(
                serde_json::from_str::<PropagationSettings>(&saved).unwrap(),
                settings
            );
        }
    }

    #[test]
    fn settings_normalization_bounds_expensive_inputs() {
        let settings = PropagationSettings {
            p1812_time_percent: 99.0,
            itm_dsm: ItmDsmSettings {
                blob_max_range_m: 50_000.0,
                link_half_width_m: 500.0,
                surface_context_m: 10_000.0,
                dsm_resolution_m: 0.01,
                ..ItmDsmSettings::default()
            },
            ..PropagationSettings::default()
        }
        .normalized();
        assert_eq!(settings.p1812_time_percent, 50.0);
        assert_eq!(settings.itm_dsm.blob_max_range_m, 1_000.0);
        assert_eq!(settings.itm_dsm.link_half_width_m, 25.0);
        assert_eq!(settings.itm_dsm.surface_context_m, 500.0);
        assert_eq!(settings.itm_dsm.dsm_resolution_m, 0.5);
    }

    #[test]
    fn both_supported_models_have_matching_provenance() {
        for model in PropagationModel::ALL {
            assert_eq!(model.profile_method().label(), model.label());
        }
    }
}
