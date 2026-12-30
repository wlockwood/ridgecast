//! Bounded, worker-side planning for a chain of proposed repeater sites.
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use crate::engine::ambient_noise::AmbientNoiseConfig;
use crate::engine::landcover::{LandCoverClass, LandCoverConfig, LandCoverManager};
use crate::engine::population::PopulationManager;
use crate::engine::site_finder::constraints::{
    PlacementDecision, PlacementInput, PlacementReport, PlacementRules, SiteFacts,
};
use crate::engine::terrain::{ElevationSource, TerrainManager, haversine_distance_m};
use crate::graph::models::SystemProfile;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};

/// Value of the shared cancellation counter while a search is live; any other value (the owner
/// bumps it) means cancelled or superseded.
pub const ACTIVE: u64 = 1;
/// Most corridor sections a search may be divided into; longer routes must be split by the user.
pub const MAX_SEGMENTS: usize = 24;
/// Cap on hop (edge) evaluations per search, bounding terrain and propagation work.
pub const MAX_EDGE_EVALUATIONS: usize = 1_200;
pub const MAX_SUPPLIED_CANDIDATES: usize = 32;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SuppliedRepeaterCandidate {
    pub id: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub provenance: String,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", content = "candidates", rename_all = "snake_case")]
pub enum RepeaterCandidateMode {
    #[default]
    Corridor,
    Supplied(Vec<SuppliedRepeaterCandidate>),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RepeaterExclusionPolygon {
    pub id: String,
    /// WGS84 (latitude, longitude); a boundary also excludes a candidate.
    pub vertices: Vec<(f64, f64)>,
}

/// Rejects supplied-candidate and exclusion-polygon inputs that are out of range, duplicated,
/// degenerate (zero area) or cross the date line. Cheap, so safe on any thread.
pub fn validate_candidate_inputs(
    mode: &RepeaterCandidateMode,
    exclusions: &[RepeaterExclusionPolygon],
) -> Result<(), String> {
    if let RepeaterCandidateMode::Supplied(candidates) = mode {
        if candidates.is_empty() || candidates.len() > MAX_SUPPLIED_CANDIDATES {
            return Err(format!(
                "Supply 1..={MAX_SUPPLIED_CANDIDATES} repeater candidates."
            ));
        }
        let mut ids = HashSet::new();
        let mut coordinates = HashSet::new();
        for candidate in candidates {
            if candidate.id.trim().is_empty()
                || candidate.id.len() > 256
                || candidate.provenance.len() > 1024
                || !ids.insert(&candidate.id)
                || !valid_candidate_coordinate(candidate.lat, candidate.lon)
                || !coordinates.insert((
                    (candidate.lat * 1e7).round() as i64,
                    (candidate.lon * 1e7).round() as i64,
                ))
            {
                return Err("Candidates require unique nonempty IDs and distinct finite WGS84 coordinates (latitude −85..85).".into());
            }
        }
    }
    if exclusions.len() > 32 {
        return Err("At most 32 exclusion polygons are supported.".into());
    }
    let mut ids = HashSet::new();
    for polygon in exclusions {
        if polygon.id.trim().is_empty()
            || polygon.id.len() > 256
            || !ids.insert(&polygon.id)
            || !(3..=256).contains(&polygon.vertices.len())
            || polygon
                .vertices
                .iter()
                .any(|&(lat, lon)| !valid_candidate_coordinate(lat, lon))
            || polygon
                .vertices
                .iter()
                .zip(polygon.vertices.iter().cycle().skip(1))
                .take(polygon.vertices.len())
                .any(|(first, second)| (first.1 - second.1).abs() > 180.0)
        {
            return Err("Exclusion polygons need unique IDs, 3..256 finite vertices (latitude −85..85), and must not cross the date line.".into());
        }
        let area: f64 = polygon
            .vertices
            .iter()
            .zip(polygon.vertices.iter().cycle().skip(1))
            .take(polygon.vertices.len())
            .map(|(&(y1, x1), &(y2, x2))| x1 * y2 - x2 * y1)
            .sum();
        if area.abs() < 1e-14 {
            return Err("An exclusion polygon has zero area.".into());
        }
    }
    Ok(())
}

/// Latitude is limited to +/-85 degrees to stay clear of the polar distortion the planar
/// corridor math below does not handle. Exclusion-polygon vertices share the limit on purpose:
/// they are tested in the same planar frame, and the validation error says so.
fn valid_candidate_coordinate(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-85.0..=85.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

/// Point-in-polygon test (ray casting in raw lat/lon degrees) against any polygon; points on an
/// edge count as inside. Valid because polygons are rejected if they cross the date line.
pub fn candidate_is_excluded(lat: f64, lon: f64, polygons: &[RepeaterExclusionPolygon]) -> bool {
    polygons.iter().any(|polygon| {
        let mut inside = false;
        for (&(y1, x1), &(y2, x2)) in polygon
            .vertices
            .iter()
            .zip(polygon.vertices.iter().cycle().skip(1))
            .take(polygon.vertices.len())
        {
            let cross = (lon - x1) * (y2 - y1) - (lat - y1) * (x2 - x1);
            if cross.abs() < 1e-12
                && lon >= x1.min(x2)
                && lon <= x1.max(x2)
                && lat >= y1.min(y2)
                && lat <= y1.max(y2)
            {
                return true;
            }
            if (y1 > lat) != (y2 > lat) && lon < (x2 - x1) * (lat - y1) / (y2 - y1) + x1 {
                inside = !inside;
            }
        }
        inside
    })
}

/// A finished chain: `points[0]` is the source and the last is the target. `hop_margins_db[i]`
/// is the margin of hop `i` to `i + 1`. The remaining fields snapshot the inputs the plan was
/// computed with, so applying it later does not depend on UI state that may have changed.
#[derive(Clone)]
pub struct RepeaterPathPlan {
    pub placement: Option<PlacementReport>,
    pub candidate_ids: Vec<Option<String>>,
    pub candidate_mode: RepeaterCandidateMode,
    pub exclusions: Vec<RepeaterExclusionPolygon>,
    pub points: Vec<(f64, f64)>,
    pub hop_margins_db: Vec<f64>,
    pub source: NodeProfile,
    pub target: NodeProfile,
    pub source_rf: ResolvedNodeProfile,
    pub target_rf: ResolvedNodeProfile,
    pub template: ResolvedNodeProfile,
    pub frequency_mhz: f64,
    pub land_cover_config: LandCoverConfig,
    pub propagation_settings: crate::engine::propagation::PropagationSettings,
    pub ambient_noise_config: AmbientNoiseConfig,
    pub snr_marginal_db: f64,
    pub source_system: Option<SystemProfile>,
    pub target_system: Option<SystemProfile>,
}

/// UI-side state for the repeater planner window. The search itself runs on a worker and
/// reports through `receiver`; `cancellation` is the counter checked against `ACTIVE`.
pub struct RepeaterPathState {
    /// Document the plan belongs to, so a plan is not applied to a different network.
    pub document_epoch: Option<u64>,
    pub relay_system_id: Option<String>,
    pub supplied_mode: bool,
    pub candidates_json: String,
    pub exclusions_json: String,
    pub open: bool,
    pub max_hop_km: f64,
    pub minimum_margin_db: f64,
    pub allowed_classes: HashSet<u8>,
    pub status: String,
    pub plan: Option<RepeaterPathPlan>,
    pub receiver: Option<mpsc::Receiver<Result<RepeaterPathPlan, String>>>,
    pub cancellation: Option<Arc<AtomicU64>>,
}

impl Default for RepeaterPathState {
    fn default() -> Self {
        // Default to land where a mast is plausible: no water, ice, wetlands or missing data.
        let allowed_classes = LandCoverClass::all()
            .iter()
            .copied()
            .filter(|class| {
                !matches!(
                    class,
                    LandCoverClass::NoData
                        | LandCoverClass::OpenWater
                        | LandCoverClass::PerennialIceSnow
                        | LandCoverClass::WoodyWetlands
                        | LandCoverClass::EmergentHerbaceousWetlands
                )
            })
            .map(|class| class as u8)
            .collect();
        Self {
            document_epoch: None,
            relay_system_id: None,
            supplied_mode: false,
            candidates_json: "[]".into(),
            exclusions_json: "[]".into(),
            open: false,
            max_hop_km: 10.0,
            minimum_margin_db: 0.0,
            allowed_classes,
            status: String::new(),
            plan: None,
            receiver: None,
            cancellation: None,
        }
    }
}

#[derive(Clone)]
pub struct SearchRequest {
    pub placement: PlacementInput,
    pub candidate_mode: RepeaterCandidateMode,
    pub exclusions: Vec<RepeaterExclusionPolygon>,
    pub source: NodeProfile,
    pub target: NodeProfile,
    pub source_rf: ResolvedNodeProfile,
    pub target_rf: ResolvedNodeProfile,
    pub template: ResolvedNodeProfile,
    pub frequency_mhz: f64,
    pub max_hop_m: f64,
    pub minimum_margin_db: f64,
    pub allowed_classes: HashSet<u8>,
    pub land_cover_config: LandCoverConfig,
    pub propagation_settings: crate::engine::propagation::PropagationSettings,
    pub ambient_noise_config: AmbientNoiseConfig,
    pub snr_marginal_db: f64,
    pub source_system: Option<SystemProfile>,
    pub target_system: Option<SystemProfile>,
}

/// A potential site in the layered search graph. `source_index` is the position in the supplied
/// list (None for endpoints and generated corridor sites). In corridor mode hops only connect to
/// later layers; supplied sites all share layer 1 and may chain in any order.
#[derive(Clone, Copy)]
pub struct Candidate {
    pub source_index: Option<usize>,
    pub lat: f64,
    pub lon: f64,
    /// 0 is the source endpoint; the target endpoint has the highest layer.
    pub layer: usize,
    pub receiver_noise_floor_dbm: Option<f64>,
}

/// Outcome of evaluating one hop. `Viable` carries the bidirectional margin in dB;
/// `MissingData` means terrain, land cover or noise inputs were incomplete, which is not the
/// same as a weak link and must not be cached as one.
pub enum HopCheck {
    Viable(f64),
    TooWeak,
    MissingData,
    Cancelled,
    SettingsChanged,
}

pub struct HopBudget {
    pub geometric_elevation_deg: f64,
    pub forward_loss_db: f64,
    pub reverse_loss_db: f64,
    pub src_noise_floor_dbm: f64,
    pub dst_noise_floor_dbm: f64,
}

/// True once the owner has changed the counter away from `ACTIVE`.
pub fn cancelled(flag: &AtomicU64) -> bool {
    flag.load(Ordering::Relaxed) != ACTIVE
}

/// False if the global propagation settings changed since the request was captured, in which
/// case results computed for it would be stale and the search must stop.
pub fn propagation_settings_current(request: &SearchRequest) -> bool {
    crate::engine::propagation::settings() == request.propagation_settings.clone().normalized()
}

/// Loads the cached land-cover tile for the 1-degree cell containing the point, at most once per
/// cell per search. Never downloads; a tile that is not cached stays missing.
pub fn warm_cached_class_tile(
    land_cover: &LandCoverManager,
    lat: f64,
    lon: f64,
    warmed: &mut HashSet<(i32, i32)>,
) {
    let key = (lat.floor() as i32, lon.floor() as i32);
    if warmed.insert(key) {
        land_cover.load_cached_tile_for_point(lat, lon);
    }
}

/// Builds the layered site list: source (layer 0), candidates, target (last layer). Returns
/// `(sites, missing_tile_count, no_data_count)` for sites dropped for lack of land-cover data.
/// Supplied mode uses the user's points (sorted by id for determinism, all in layer 1); corridor
/// mode generates three lanes per section, offset sideways by a quarter of the max hop, with
/// sections sized to 0.6 of the max hop so adjacent layers are comfortably in range.
pub fn candidate_sites(
    request: &SearchRequest,
    land_cover: &LandCoverManager,
    cancellation: &AtomicU64,
    warmed: &mut HashSet<(i32, i32)>,
) -> Result<(Vec<Candidate>, usize, usize), String> {
    if request.placement.settings().active() {
        return Err(
            "Use solve to evaluate constrained repeaters with terrain and placement evidence."
                .into(),
        );
    }
    screened_candidates(
        request,
        |lat, lon| !candidate_is_excluded(lat, lon, &request.exclusions),
        land_cover,
        cancellation,
        warmed,
    )
}

fn screened_candidates(
    request: &SearchRequest,
    mut allowed: impl FnMut(f64, f64) -> bool,
    land_cover: &LandCoverManager,
    cancellation: &AtomicU64,
    warmed: &mut HashSet<(i32, i32)>,
) -> Result<(Vec<Candidate>, usize, usize), String> {
    validate_candidate_inputs(&request.candidate_mode, &request.exclusions)?;
    let start = (request.source.lat, request.source.lon);
    let end = (request.target.lat, request.target.lon);
    if !valid_candidate_coordinate(start.0, start.1)
        || !valid_candidate_coordinate(end.0, end.1)
        || !request.max_hop_m.is_finite()
        || !(500.0..=50_000.0).contains(&request.max_hop_m)
        || !request.frequency_mhz.is_finite()
        || request.frequency_mhz <= 0.0
        || !request.minimum_margin_db.is_finite()
        || !request.snr_marginal_db.is_finite()
    {
        return Err("Invalid endpoint coordinates, frequency, or repeater hop constraints.".into());
    }
    crate::engine::site_assumptions::SiteFinderRadioAssumptions {
        transmitter: request.source_rf.clone(),
        receiver: request.target_rf.clone(),
    }
    .validate()?;
    crate::engine::site_assumptions::SiteFinderRadioAssumptions {
        transmitter: request.template.clone(),
        receiver: request.template.clone(),
    }
    .validate()?;
    let distance = haversine_distance_m(start.0, start.1, end.0, end.1);
    if !distance.is_finite() || distance < 1.0 {
        return Err("Select two distinct nodes with valid coordinates.".into());
    }
    if start.0.abs() > 85.0 || end.0.abs() > 85.0 || (start.1 - end.1).abs() > 180.0 {
        return Err(
            "This bounded corridor search does not cross polar regions or the date line.".into(),
        );
    }
    if let RepeaterCandidateMode::Supplied(candidates) = &request.candidate_mode {
        let mut sites = vec![Candidate {
            source_index: None,
            lat: start.0,
            lon: start.1,
            layer: 0,
            receiver_noise_floor_dbm: None,
        }];
        let mut missing = 0;
        let mut no_data = 0;
        let mut ordered: Vec<_> = candidates.iter().enumerate().collect();
        ordered.sort_by(|(_, a), (_, b)| a.id.cmp(&b.id));
        for (index, candidate) in ordered {
            if cancelled(cancellation) {
                return Err("Repeater search cancelled.".into());
            }
            if haversine_distance_m(candidate.lat, candidate.lon, start.0, start.1) < 1.0
                || haversine_distance_m(candidate.lat, candidate.lon, end.0, end.1) < 1.0
            {
                return Err("A supplied candidate duplicates an endpoint.".into());
            }
            if !allowed(candidate.lat, candidate.lon) {
                continue;
            }
            warm_cached_class_tile(land_cover, candidate.lat, candidate.lon, warmed);
            let Some(tile) = land_cover.loaded_tile_for_point(candidate.lat, candidate.lon) else {
                missing += 1;
                continue;
            };
            let class = LandCoverClass::from_value(tile.get_pixel(candidate.lat, candidate.lon));
            if class == LandCoverClass::NoData {
                no_data += 1;
                continue;
            }
            if request.allowed_classes.contains(&(class as u8)) {
                sites.push(Candidate {
                    source_index: Some(index),
                    lat: candidate.lat,
                    lon: candidate.lon,
                    layer: 1,
                    receiver_noise_floor_dbm: None,
                });
            }
        }
        sites.push(Candidate {
            source_index: None,
            lat: end.0,
            lon: end.1,
            layer: 2,
            receiver_noise_floor_dbm: None,
        });
        return Ok((sites, missing, no_data));
    }
    let segments = (distance / (request.max_hop_m * 0.6)).ceil().max(2.0) as usize;
    if segments > MAX_SEGMENTS {
        return Err(format!(
            "The selected nodes are too far apart for this hop limit. Increase the maximum hop distance or plan a shorter section (limit: {MAX_SEGMENTS} search sections)."
        ));
    }
    let mean_lat = (start.0 + end.0) * 0.5;
    // Local flat-earth meters per degree; longitude shrinks with cos(lat), floored near the poles.
    let lat_scale = 111_320.0;
    let lon_scale = 111_320.0 * mean_lat.to_radians().cos().abs().max(0.05);
    let east = (end.1 - start.1) * lon_scale;
    let north = (end.0 - start.0) * lat_scale;
    let length = east.hypot(north).max(1.0);
    let side_east = -north / length;
    let side_north = east / length;
    let mut sites = vec![Candidate {
        source_index: None,
        lat: start.0,
        lon: start.1,
        layer: 0,
        receiver_noise_floor_dbm: None,
    }];
    let mut missing_tiles = 0;
    let mut no_data = 0;
    for layer in 1..segments {
        if cancelled(cancellation) {
            return Err("Repeater search cancelled.".into());
        }
        let t = layer as f64 / segments as f64;
        for lane in [-1.0, 0.0, 1.0] {
            let offset = lane * request.max_hop_m * 0.25;
            let lat = start.0 + (end.0 - start.0) * t + side_north * offset / lat_scale;
            let lon = start.1 + (end.1 - start.1) * t + side_east * offset / lon_scale;
            if !allowed(lat, lon) {
                continue;
            }
            warm_cached_class_tile(land_cover, lat, lon, warmed);
            let Some(tile) = land_cover.loaded_tile_for_point(lat, lon) else {
                missing_tiles += 1;
                continue;
            };
            let class = LandCoverClass::from_value(tile.get_pixel(lat, lon));
            if class == LandCoverClass::NoData {
                no_data += 1;
                continue;
            }
            if request.allowed_classes.contains(&(class as u8)) {
                sites.push(Candidate {
                    source_index: None,
                    lat,
                    lon,
                    layer,
                    receiver_noise_floor_dbm: None,
                });
            }
        }
    }
    sites.push(Candidate {
        source_index: None,
        lat: end.0,
        lon: end.1,
        layer: segments,
        receiver_noise_floor_dbm: None,
    });
    Ok((sites, missing_tiles, no_data))
}

/// Installation for a new site. A system contributes equipment and a fixed bearing;
/// site measurements and tracking another network node do not transfer.
pub fn relay_template(system: Option<&SystemProfile>) -> ResolvedNodeProfile {
    let mut template = NodeProfile::default().resolve(system);
    template.antenna_azimuth_target_id = None;
    template
}

/// Freeze the investigated installation into the new node's own RF overrides.
pub fn relay_node(template: &ResolvedNodeProfile) -> NodeProfile {
    NodeProfile {
        tx_power_dbm: Some(template.tx_power_dbm),
        rx_sensitivity_dbm: Some(template.rx_sensitivity_dbm),
        receiver_noise_figure_db: Some(template.receiver_noise_figure_db),
        noise_equivalent_bandwidth_hz: Some(template.noise_equivalent_bandwidth_hz),
        equipment_configuration_id: Some(template.equipment_configuration_id.clone()),
        noise_floor_mode: template.noise_floor_mode,
        measured_noise_floors: template.measured_noise_floors.clone(),
        antenna_gain_dbi: Some(template.antenna_gain_dbi),
        antenna_height_agl: Some(template.antenna_height_agl),
        antenna_height_reference: Some(template.antenna_height_reference),
        system_loss_db: Some(template.system_loss_db),
        antenna_directional: Some(template.antenna_directional),
        antenna_elevation_deg: template.antenna_elevation_deg,
        antenna_vertical_response: template.antenna_vertical_response.clone(),
        antenna_pattern: template.antenna_pattern.clone(),
        antenna_azimuth_deg: Some(template.antenna_azimuth_deg),
        antenna_front_to_back_db: Some(template.antenna_front_to_back_db),
        ..NodeProfile::default()
    }
}

/// Radio profile for a site: the source or target profile at the endpoints, the repeater
/// template elsewhere, moved to the site's coordinates.
pub fn rf_at(
    request: &SearchRequest,
    site: Candidate,
    first: bool,
    last: bool,
) -> ResolvedNodeProfile {
    let mut rf = if first {
        request.source_rf.clone()
    } else if last {
        request.target_rf.clone()
    } else {
        request.template.clone()
    };
    rf.lat = site.lat;
    rf.lon = site.lon;
    rf
}

pub struct HopContext<'a> {
    pub request: &'a SearchRequest,
    pub terrain: &'a TerrainManager,
    pub land_cover: &'a LandCoverManager,
    pub cancellation: &'a AtomicU64,
    pub warmed: &'a mut HashSet<(i32, i32)>,
}

impl HopContext<'_> {
    /// Evaluates one hop on a worker: samples terrain (about every 30 m, 10..=600 points), builds a
    /// clutter profile when land cover is enabled, computes loss in both directions, and applies
    /// the margin threshold. Any missing elevation or class data yields `MissingData`, never a
    /// guess from fallback elevations.
    fn check(
        &mut self,
        from: Candidate,
        to: Candidate,
        from_endpoint: bool,
        to_endpoint: bool,
    ) -> HopCheck {
        let request = self.request;
        let terrain = self.terrain;
        let land_cover = self.land_cover;
        let cancellation = self.cancellation;
        let warmed = &mut *self.warmed;
        if cancelled(cancellation) {
            return HopCheck::Cancelled;
        }
        if !propagation_settings_current(request) {
            return HopCheck::SettingsChanged;
        }
        let distance = haversine_distance_m(from.lat, from.lon, to.lat, to.lon);
        let point_count = ((distance / 30.0).ceil() as usize).clamp(10, 600);
        let samples = terrain.generate_profile_samples(
            from.lat,
            from.lon,
            to.lat,
            to.lon,
            point_count,
            Some(cancellation),
            ACTIVE,
        );
        if cancelled(cancellation) {
            return HopCheck::Cancelled;
        }
        if samples.len() != point_count
            || samples.iter().any(|sample| {
                sample.source == ElevationSource::Fallback || !sample.elevation_m.is_finite()
            })
        {
            return HopCheck::MissingData;
        }
        let profile: Vec<f64> = samples
            .into_iter()
            .map(|sample| sample.elevation_m)
            .collect();
        if request.land_cover_config.enabled {
            for index in 0..point_count {
                if index % 10 == 0 && cancelled(cancellation) {
                    return HopCheck::Cancelled;
                }
                let fraction = index as f64 / (point_count - 1) as f64;
                let lat = from.lat + (to.lat - from.lat) * fraction;
                let lon = from.lon + (to.lon - from.lon) * fraction;
                warm_cached_class_tile(land_cover, lat, lon, warmed);
            }
        }
        let classes = if request.land_cover_config.enabled {
            land_cover.generate_class_profile(
                from.lat,
                from.lon,
                to.lat,
                to.lon,
                point_count,
                Some(cancellation),
                ACTIVE,
            )
        } else {
            vec![0; point_count]
        };
        if cancelled(cancellation) {
            return HopCheck::Cancelled;
        }
        if classes.len() != point_count
            || (request.land_cover_config.enabled
                && classes
                    .iter()
                    .any(|class| LandCoverClass::from_value(*class) == LandCoverClass::NoData))
        {
            return HopCheck::MissingData;
        }
        let clutter: Vec<f64> = classes
            .iter()
            .map(|class| request.land_cover_config.clutter_height(*class))
            .collect();
        let src = rf_at(request, from, from_endpoint, false);
        let dst = rf_at(request, to, false, to_endpoint);
        if !crate::engine::link_budget::node_types_can_link(&src, &dst) {
            return HopCheck::TooWeak;
        }
        let first_clutter = clutter[0];
        let last_clutter = clutter[clutter.len() - 1];
        let tx_height = src.height_agl_over(first_clutter);
        let rx_height = dst.height_agl_over(last_clutter);
        let step_m = distance / (point_count - 1) as f64;
        let forward_loss = directional_path_loss(
            request,
            &profile,
            &classes,
            &clutter,
            DirectionalPath {
                heights_agl_m: [tx_height, rx_height],
                step_m,
                endpoints: [(from.lat, from.lon), (to.lat, to.lon)],
            },
        );
        let reverse_profile: Vec<f64> = profile.iter().rev().copied().collect();
        let reverse_classes: Vec<u8> = classes.iter().rev().copied().collect();
        let reverse_clutter: Vec<f64> = clutter.iter().rev().copied().collect();
        let reverse_loss = directional_path_loss(
            request,
            &reverse_profile,
            &reverse_classes,
            &reverse_clutter,
            DirectionalPath {
                heights_agl_m: [rx_height, tx_height],
                step_m,
                endpoints: [(to.lat, to.lon), (from.lat, from.lon)],
            },
        );
        if !propagation_settings_current(request) {
            return HopCheck::SettingsChanged;
        }
        if !forward_loss.is_finite() || !reverse_loss.is_finite() {
            return HopCheck::MissingData;
        }
        let (Some(from_noise), Some(to_noise)) =
            (from.receiver_noise_floor_dbm, to.receiver_noise_floor_dbm)
        else {
            return HopCheck::MissingData;
        };
        let bearing = crate::graph::models::bearing_deg(from.lat, from.lon, to.lat, to.lon);
        let reverse_bearing = crate::graph::models::bearing_deg(to.lat, to.lon, from.lat, from.lon);
        let margin = bidirectional_margin(
            &src,
            &dst,
            bearing,
            reverse_bearing,
            HopBudget {
                geometric_elevation_deg: crate::graph::models::ray_elevation_deg(
                    profile[0] + tx_height,
                    profile[profile.len() - 1] + rx_height,
                    distance,
                ),
                forward_loss_db: forward_loss,
                reverse_loss_db: reverse_loss,
                src_noise_floor_dbm: from_noise,
                dst_noise_floor_dbm: to_noise,
            },
        );
        if !margin.is_finite() {
            return HopCheck::MissingData;
        }
        if meets_hop_threshold(margin, request.minimum_margin_db, request.snr_marginal_db) {
            HopCheck::Viable(margin)
        } else {
            HopCheck::TooWeak
        }
    }
}

/// A hop passes when its margin reaches both the user's minimum and the network's marginal-SNR
/// cutoff, whichever is higher, so a plan never includes a link the network would not draw.
pub fn meets_hop_threshold(margin_db: f64, requested_db: f64, network_cutoff_db: f64) -> bool {
    margin_db.is_finite() && margin_db >= requested_db.max(network_cutoff_db)
}

/// Margin in dB over each receiver's noise floor, for the worse of the two directions.
/// Each direction uses the transmit EIRP and receive gain along the actual bearing and
/// elevation angle (negated for the reverse ray), minus the receiver's system loss.
pub fn bidirectional_margin(
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    bearing: f64,
    reverse_bearing: f64,
    budget: HopBudget,
) -> f64 {
    let forward = src.prediction_for_ray_dbm(bearing, budget.geometric_elevation_deg)
        - budget.forward_loss_db
        + dst.gain_for_ray_dbi(reverse_bearing, -budget.geometric_elevation_deg)
        - dst.system_loss_db
        - budget.dst_noise_floor_dbm;
    let reverse = dst.prediction_for_ray_dbm(reverse_bearing, -budget.geometric_elevation_deg)
        - budget.reverse_loss_db
        + src.gain_for_ray_dbi(bearing, budget.geometric_elevation_deg)
        - src.system_loss_db
        - budget.src_noise_floor_dbm;
    forward.min(reverse)
}

/// One direction of a hop: antenna heights above ground (transmitter first), profile sample
/// spacing in meters, and (lat, lon) of the transmit and receive ends.
pub struct DirectionalPath {
    pub heights_agl_m: [f64; 2],
    pub step_m: f64,
    pub endpoints: [(f64, f64); 2],
}

/// Path loss in dB from the transmit end to the receive end of `profile` (meters). Clutter is
/// supplied to the model directly, except for the complete P.1812 model with land cover on and
/// unclassified samples, where it computes clutter itself. Legacy-clutter models then add an
/// excess-loss term. Returns a non-finite value when the model cannot evaluate the path.
pub fn directional_path_loss(
    request: &SearchRequest,
    profile: &[f64],
    classes: &[u8],
    clutter: &[f64],
    path: DirectionalPath,
) -> f64 {
    if profile.len() < 2 || clutter.len() != profile.len() || classes.len() != profile.len() {
        return f64::NAN;
    }
    let [tx_height, rx_height] = path.heights_agl_m;
    let step_m = path.step_m;
    let mut loss =
        crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
            &request.propagation_settings,
            request.frequency_mhz,
            tx_height,
            rx_height,
            step_m,
            profile,
            crate::engine::propagation::TerminalContext {
                receiver_at_start: false,
                endpoints: Some(path.endpoints),
                clutter_profile: if request.propagation_settings.model
                    == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                    && request.land_cover_config.enabled
                    && classes.contains(&0)
                {
                    None
                } else {
                    Some(clutter)
                },
                tx_height_agl_m: tx_height,
                rx_height_agl_m: rx_height,
                tx_clutter_m: clutter[0],
                rx_clutter_m: clutter[clutter.len() - 1],
            },
        )
        .path_loss_db;
    if request.land_cover_config.enabled
        && request.propagation_settings.uses_legacy_clutter_penalty()
    {
        loss += crate::engine::itm_dsm::clutter_excess_db_with_settings(
            &request.propagation_settings,
            loss,
            profile,
            clutter,
            classes,
            crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
            tx_height,
            rx_height,
            step_m,
            request.frequency_mhz,
            &request.land_cover_config,
        );
    }
    loss
}

/// Finds the fewest-hop qualifying chain from source to target. Runs on a worker and polls
/// `cancellation`. Errs, with a user-facing explanation, when a direct hop already works, no
/// candidates survive, no chain meets the constraints, or inputs change mid-search.
pub fn solve(
    mut request: SearchRequest,
    terrain: &TerrainManager,
    land_cover: &LandCoverManager,
    population: &PopulationManager,
    cancellation: &AtomicU64,
) -> Result<RepeaterPathPlan, String> {
    // A proposed chain has a single operating frequency. The endpoints
    // must agree on it before we sample noise or evaluate even the first hop.
    request.frequency_mhz = request
        .source_rf
        .radio
        .pair_mhz(request.target_rf.radio, request.frequency_mhz)
        .ok_or("Choose endpoints on separate sites that can use a common carrier.")?;
    let mut warmed = HashSet::new();
    let rules = PlacementRules::compile(&request.placement, &|| cancelled(cancellation))?;
    let mut placement = request
        .placement
        .settings()
        .active()
        .then(|| PlacementReport::new(&request.placement, &rules));
    if let Some(report) = &mut placement
        && report.settings.max_slope_deg.is_some()
    {
        report.terrain = Some(rules.receipt(terrain)?.terrain);
    }
    if matches!(request.candidate_mode, RepeaterCandidateMode::Corridor)
        && !rules.hosts().is_empty()
    {
        if rules.hosts().len() > MAX_SUPPLIED_CANDIDATES {
            return Err(
                "Choose a willing-host inventory of at most 32 points for chain search.".into(),
            );
        }
        request.candidate_mode = RepeaterCandidateMode::Supplied(
            rules
                .hosts()
                .iter()
                .enumerate()
                .map(|(index, &(lat, lon))| SuppliedRepeaterCandidate {
                    id: format!("host-{}", index + 1),
                    lat,
                    lon,
                    provenance: "Willing host layer".into(),
                })
                .collect(),
        );
    }
    let facts = |lat, lon| {
        rules.terrain_facts(
            SiteFacts::new(lat, lon, request.template.antenna_height_agl),
            terrain,
        )
    };
    let allowed = |lat, lon| {
        if candidate_is_excluded(lat, lon, &request.exclusions) {
            if let Some(report) = &mut placement {
                report.record(PlacementDecision::Rejected("Excluded by chain polygon"));
            }
            return false;
        }
        placement
            .as_mut()
            .is_none_or(|report| report.record(rules.evaluate(&facts(lat, lon))))
    };
    let (mut sites, missing_tiles, no_data) =
        screened_candidates(&request, allowed, land_cover, cancellation, &mut warmed)?;
    if placement
        .as_ref()
        .is_some_and(|report| !report.terrain_current(terrain))
    {
        return Err(crate::engine::site_finder::constraints::PlacementTerrain::CHANGED.into());
    }
    let placement_summary = placement
        .as_ref()
        .map(PlacementReport::summary)
        .unwrap_or_default();
    let last_index = sites.len() - 1;
    for (index, site) in sites.iter_mut().enumerate() {
        if cancelled(cancellation) {
            return Err("Repeater search cancelled.".into());
        }
        let rf = rf_at(&request, *site, index == 0, index == last_index);
        let noise = crate::engine::ambient_noise::calculate_for_node(
            &rf,
            request.frequency_mhz,
            land_cover,
            Some(population),
            &request.ambient_noise_config,
            Some(cancellation),
            ACTIVE,
        );
        site.receiver_noise_floor_dbm = Some(noise.effective_noise_floor_dbm);
    }
    let mut hops = HopContext {
        request: &request,
        terrain,
        land_cover,
        cancellation,
        warmed: &mut warmed,
    };
    let direct_distance = haversine_distance_m(
        request.source.lat,
        request.source.lon,
        request.target.lat,
        request.target.lon,
    );
    if direct_distance <= request.max_hop_m {
        match hops.check(sites[0], sites[sites.len() - 1], true, true) {
            HopCheck::Viable(_) => return Err(
                "The two endpoints already have a qualifying direct hop; no repeater is needed."
                    .into(),
            ),
            HopCheck::SettingsChanged => {
                return Err("Propagation settings changed during the search. Search again.".into());
            }
            HopCheck::Cancelled => return Err("Repeater search cancelled.".into()),
            _ => {}
        }
    }
    if sites.len() <= 2 {
        return Err(format!(
            "No eligible repeater candidates were found in this bounded search. Missing NLCD tiles: {missing_tiles}; NoData pixels: {no_data}. Load land-cover data or allow more classes. {placement_summary}"
        ));
    }
    let (previous, margins, missing_edges) = find_candidate_route(
        &sites,
        matches!(request.candidate_mode, RepeaterCandidateMode::Corridor),
        request.max_hop_m,
        cancellation,
        |i, j| hops.check(sites[i], sites[j], i == 0, j == sites.len() - 1),
    )?;
    let mut cursor = sites.len() - 1;
    if previous[cursor].is_none() {
        return Err(format!(
            "This bounded search found no modeled chain meeting the hop and land-cover constraints. {missing_tiles} candidate sites lacked NLCD tiles, {no_data} had NoData classes, and {missing_edges} potential hops lacked terrain or clutter data. {placement_summary}"
        ));
    }
    let mut indices = vec![cursor];
    while let Some(parent) = previous[cursor] {
        cursor = parent;
        indices.push(cursor);
    }
    indices.reverse();
    if placement.is_some() {
        // All relays use the same installation. The shortest qualifying
        // chain also minimizes kit count and total installation cost.
        let mut relays = Vec::new();
        for &index in &indices[1..indices.len() - 1] {
            if cancelled(cancellation) {
                return Err("Repeater search cancelled.".into());
            }
            relays.push(facts(sites[index].lat, sites[index].lon));
        }
        let decision = rules.evaluate_group(&relays);
        if !decision.accepted() {
            return Err(format!(
                "No feasible placement. {}. {placement_summary}",
                decision.reason()
            ));
        }
    }
    if !propagation_settings_current(&request) || cancelled(cancellation) {
        return Err("Search inputs changed before the proposal was ready. Search again.".into());
    }
    let points = indices
        .iter()
        .map(|&index| (sites[index].lat, sites[index].lon))
        .collect();
    let hop_margins_db = indices
        .iter()
        .skip(1)
        .map(|&index| margins[index])
        .collect();
    let candidate_ids = indices
        .iter()
        .map(
            |&index| match (&request.candidate_mode, sites[index].source_index) {
                (RepeaterCandidateMode::Supplied(supplied), Some(source)) => {
                    Some(supplied[source].id.clone())
                }
                _ => None,
            },
        )
        .collect();
    if placement
        .as_ref()
        .is_some_and(|report| !report.terrain_current(terrain))
    {
        return Err(crate::engine::site_finder::constraints::PlacementTerrain::CHANGED.into());
    }
    Ok(RepeaterPathPlan {
        placement,
        candidate_ids,
        candidate_mode: request.candidate_mode,
        exclusions: request.exclusions,
        points,
        hop_margins_db,
        source: request.source,
        target: request.target,
        source_rf: request.source_rf,
        target_rf: request.target_rf,
        template: request.template,
        frequency_mhz: request.frequency_mhz,
        land_cover_config: request.land_cover_config,
        propagation_settings: request.propagation_settings,
        ambient_noise_config: request.ambient_noise_config,
        snr_marginal_db: request.snr_marginal_db,
        source_system: request.source_system,
        target_system: request.target_system,
    })
}

/// Positive edge costs prioritize fewer hops, then stronger bidirectional margins.
/// Supplied sites form a bounded general graph; corridor sites retain forward layers.
/// Each hop costs 1 plus a margin-based tiebreak below 0.01, so a longer chain never wins.
/// Fields: predecessor per site, margin of the hop into each site, and the count of hops
/// skipped for missing data.
type CandidateRoute = (Vec<Option<usize>>, Vec<f64>, usize);
/// Shortest-path search over `check`ed hops from site 0 to the last site. The last site has no
/// predecessor when unreachable. Errs on cancellation, changed settings, or after
/// `MAX_EDGE_EVALUATIONS` hop checks.
fn find_candidate_route(
    sites: &[Candidate],
    corridor: bool,
    max_hop_m: f64,
    cancellation: &AtomicU64,
    mut check: impl FnMut(usize, usize) -> HopCheck,
) -> Result<CandidateRoute, String> {
    let mut costs = vec![f64::INFINITY; sites.len()];
    let mut previous = vec![None; sites.len()];
    let mut margins = vec![0.0; sites.len()];
    let mut settled = vec![false; sites.len()];
    costs[0] = 0.0;
    let mut checked = 0;
    let mut missing = 0;
    if corridor {
        // Preserve the original ordered corridor DAG, including its tie behavior.
        for i in 0..sites.len().saturating_sub(1) {
            if cancelled(cancellation) {
                return Err("Repeater search cancelled.".into());
            }
            if !costs[i].is_finite() {
                continue;
            }
            for j in i + 1..sites.len() {
                if cancelled(cancellation) {
                    return Err("Repeater search cancelled.".into());
                }
                if sites[j].layer <= sites[i].layer
                    || (i == 0 && j == sites.len() - 1)
                    || haversine_distance_m(sites[i].lat, sites[i].lon, sites[j].lat, sites[j].lon)
                        > max_hop_m
                {
                    continue;
                }
                checked += 1;
                if checked > MAX_EDGE_EVALUATIONS {
                    return Err("Repeater candidate edge evaluation limit reached.".into());
                }
                match check(i, j) {
                    HopCheck::Viable(margin) if margin.is_finite() => {
                        let cost = costs[i] + 1.0 + 0.01 / (1.0 + margin.max(0.0));
                        if cost < costs[j] {
                            costs[j] = cost;
                            previous[j] = Some(i);
                            margins[j] = margin;
                        }
                    }
                    HopCheck::MissingData => missing += 1,
                    HopCheck::Cancelled => return Err("Repeater search cancelled.".into()),
                    HopCheck::SettingsChanged => {
                        return Err("Propagation settings changed during search.".into());
                    }
                    _ => {}
                }
            }
        }
        return Ok((previous, margins, missing));
    }
    loop {
        if cancelled(cancellation) {
            return Err("Repeater search cancelled.".into());
        }
        let Some(i) = (0..sites.len())
            .filter(|&index| !settled[index] && costs[index].is_finite())
            .min_by(|&a, &b| costs[a].total_cmp(&costs[b]).then_with(|| a.cmp(&b)))
        else {
            break;
        };
        if i == sites.len() - 1 {
            break;
        }
        settled[i] = true;
        for j in 1..sites.len() {
            if settled[j]
                || i == j
                || (corridor && sites[j].layer <= sites[i].layer)
                || (i == 0 && j == sites.len() - 1)
                || haversine_distance_m(sites[i].lat, sites[i].lon, sites[j].lat, sites[j].lon)
                    > max_hop_m
            {
                continue;
            }
            if cancelled(cancellation) {
                return Err("Repeater search cancelled.".into());
            }
            checked += 1;
            if checked > MAX_EDGE_EVALUATIONS {
                return Err("Repeater candidate edge evaluation limit reached.".into());
            }
            match check(i, j) {
                HopCheck::Viable(margin) if margin.is_finite() => {
                    let cost = costs[i] + 1.0 + 0.01 / (1.0 + margin.max(0.0));
                    if cost < costs[j]
                        || (cost == costs[j] && previous[j].is_none_or(|parent| i < parent))
                    {
                        costs[j] = cost;
                        previous[j] = Some(i);
                        margins[j] = margin;
                    }
                }
                HopCheck::MissingData => missing += 1,
                HopCheck::Cancelled => return Err("Repeater search cancelled.".into()),
                HopCheck::SettingsChanged => {
                    return Err("Propagation settings changed during search.".into());
                }
                _ => {}
            }
        }
    }
    Ok((previous, margins, missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_installation_defaults_to_omni_and_applies_selected_radio_exactly() {
        let default = relay_template(None);
        assert!(!default.antenna_directional);
        assert!(default.antenna_azimuth_target_id.is_none());
        assert!(default.antenna_pattern.is_none());
        assert!(default.antenna_vertical_response.is_none());
        assert_eq!(default.antenna_elevation_deg, 0.0);
        assert!(default.measured_noise_floors.is_empty());
        assert_eq!(
            default.noise_floor_mode,
            crate::engine::ambient_noise::NoiseFloorMode::Automatic
        );
        let system = SystemProfile {
            tx_power_dbm: 31.0,
            antenna_height_agl: 12.0,
            antenna_directional: true,
            antenna_azimuth_deg: 72.0,
            antenna_azimuth_target_id: Some(8),
            ..SystemProfile::default()
        };
        let search = relay_template(Some(&system));
        assert_eq!(search.tx_power_dbm, 31.0);
        assert_eq!(search.antenna_height_agl, 12.0);
        assert!(search.antenna_directional);
        assert!(search.antenna_azimuth_target_id.is_none());
        assert_eq!(search.antenna_azimuth_deg, 72.0);
        assert_eq!(relay_node(&search).resolve(None), search);
    }

    #[test]
    fn supplied_candidate_validation_rejects_duplicates_and_unknown_coordinates() {
        let candidate = SuppliedRepeaterCandidate {
            id: "tower-a".into(),
            lat: 47.0,
            lon: -122.0,
            provenance: "user supplied".into(),
        };
        assert!(
            validate_candidate_inputs(
                &RepeaterCandidateMode::Supplied(vec![candidate.clone()]),
                &[]
            )
            .is_ok()
        );
        assert!(
            validate_candidate_inputs(
                &RepeaterCandidateMode::Supplied(vec![candidate.clone(), candidate]),
                &[]
            )
            .is_err()
        );
        let invalid = SuppliedRepeaterCandidate {
            id: "bad".into(),
            lat: f64::NAN,
            lon: 0.0,
            provenance: String::new(),
        };
        assert!(
            validate_candidate_inputs(&RepeaterCandidateMode::Supplied(vec![invalid]), &[])
                .is_err()
        );
    }

    #[test]
    fn exclusion_polygon_includes_boundary_and_does_not_infer_ownership() {
        let polygons = vec![RepeaterExclusionPolygon {
            id: "explicit-no-mast".into(),
            vertices: vec![
                (47.0, -122.0),
                (47.0, -121.9),
                (47.1, -121.9),
                (47.1, -122.0),
            ],
        }];
        assert!(validate_candidate_inputs(&RepeaterCandidateMode::Corridor, &polygons).is_ok());
        assert!(candidate_is_excluded(47.05, -121.95, &polygons));
        assert!(candidate_is_excluded(47.0, -121.95, &polygons));
        assert!(!candidate_is_excluded(47.2, -121.95, &polygons));
    }

    #[test]
    fn supplied_candidates_can_make_a_detour_against_input_order() {
        let site = |lat, lon, layer| Candidate {
            source_index: None,
            lat,
            lon,
            layer,
            receiver_noise_floor_dbm: None,
        };
        let sites = [
            site(47.0, -122.0, 0),
            site(47.01, -122.02, 1),
            site(47.02, -122.01, 1),
            site(47.03, -122.0, 2),
        ];
        let viable = |a, b| {
            if matches!((a, b), (0, 2) | (2, 1) | (1, 3)) {
                HopCheck::Viable(10.0)
            } else {
                HopCheck::TooWeak
            }
        };
        let (previous, _, _) =
            find_candidate_route(&sites, false, 10_000.0, &AtomicU64::new(ACTIVE), viable).unwrap();
        assert_eq!(previous[3], Some(1));
        assert_eq!(previous[1], Some(2));
        assert_eq!(previous[2], Some(0));
        let (previous, _, _) =
            find_candidate_route(&sites, true, 10_000.0, &AtomicU64::new(ACTIVE), viable).unwrap();
        assert_eq!(
            previous[3], None,
            "the unchanged corridor graph cannot use a same-layer detour"
        );
    }

    #[test]
    fn supplied_search_stops_after_cancel_and_missing_edges_never_connect() {
        let site = |lat, layer| Candidate {
            source_index: None,
            lat,
            lon: -122.0,
            layer,
            receiver_noise_floor_dbm: None,
        };
        let sites = [site(47.0, 0), site(47.01, 1), site(47.02, 2)];
        let flag = AtomicU64::new(ACTIVE);
        assert!(
            find_candidate_route(&sites, false, 10_000.0, &flag, |_, _| {
                flag.store(0, Ordering::Relaxed);
                HopCheck::MissingData
            })
            .is_err()
        );
        let (previous, _, missing) =
            find_candidate_route(&sites, false, 10_000.0, &AtomicU64::new(ACTIVE), |_, _| {
                HopCheck::MissingData
            })
            .unwrap();
        assert!(missing > 0);
        assert_eq!(previous[2], None);
    }

    #[test]
    fn reverse_loss_can_reject_an_otherwise_good_forward_hop() {
        let mut src = NodeProfile::default().resolve(None);
        let mut dst = NodeProfile::default().resolve(None);
        src.tx_power_dbm = 30.0;
        dst.tx_power_dbm = 30.0;
        src.rx_sensitivity_dbm = -100.0;
        dst.rx_sensitivity_dbm = -100.0;
        src.antenna_gain_dbi = 0.0;
        dst.antenna_gain_dbi = 0.0;
        src.system_loss_db = 0.0;
        dst.system_loss_db = 0.0;
        src.antenna_directional = false;
        dst.antenna_directional = false;
        assert_eq!(
            bidirectional_margin(
                &src,
                &dst,
                0.0,
                180.0,
                HopBudget {
                    geometric_elevation_deg: 0.0,
                    forward_loss_db: 100.0,
                    reverse_loss_db: 150.0,
                    src_noise_floor_dbm: -100.0,
                    dst_noise_floor_dbm: -100.0,
                }
            ),
            -20.0
        );
    }

    #[test]
    fn ambient_receiver_floor_controls_hop_margin() {
        let mut src = NodeProfile::default().resolve(None);
        let mut dst = NodeProfile::default().resolve(None);
        src.tx_power_dbm = 30.0;
        dst.tx_power_dbm = 30.0;
        src.rx_sensitivity_dbm = -110.0;
        dst.rx_sensitivity_dbm = -110.0;
        src.antenna_gain_dbi = 0.0;
        dst.antenna_gain_dbi = 0.0;
        src.system_loss_db = 0.0;
        dst.system_loss_db = 0.0;
        src.antenna_directional = false;
        dst.antenna_directional = false;
        let margin = bidirectional_margin(
            &src,
            &dst,
            0.0,
            180.0,
            HopBudget {
                geometric_elevation_deg: 0.0,
                forward_loss_db: 100.0,
                reverse_loss_db: 100.0,
                src_noise_floor_dbm: -80.0,
                dst_noise_floor_dbm: -60.0,
            },
        );
        assert_eq!(margin, -10.0);
        let raw_sensitivity_margin = bidirectional_margin(
            &src,
            &dst,
            0.0,
            180.0,
            HopBudget {
                geometric_elevation_deg: 0.0,
                forward_loss_db: 100.0,
                reverse_loss_db: 100.0,
                src_noise_floor_dbm: src.rx_sensitivity_dbm,
                dst_noise_floor_dbm: dst.rx_sensitivity_dbm,
            },
        );
        assert!(meets_hop_threshold(raw_sensitivity_margin, 0.0, 10.0));
        assert!(!meets_hop_threshold(margin, 0.0, 10.0));
    }

    #[test]
    fn uncached_nlcd_is_counted_as_missing_not_as_an_allowed_site() {
        let source = NodeProfile {
            lat: 47.0,
            lon: -122.0,
            ..Default::default()
        };
        let target = NodeProfile {
            lat: 47.03,
            lon: -122.0,
            ..Default::default()
        };
        let source_rf = source.resolve(None);
        let target_rf = target.resolve(None);
        let mut request = SearchRequest {
            placement: Default::default(),
            candidate_mode: Default::default(),
            exclusions: Vec::new(),
            source,
            target,
            source_rf: source_rf.clone(),
            target_rf,
            template: source_rf,
            frequency_mhz: 900.0,
            max_hop_m: 2_000.0,
            minimum_margin_db: 0.0,
            allowed_classes: LandCoverClass::all()
                .iter()
                .map(|class| *class as u8)
                .collect(),
            land_cover_config: LandCoverConfig::default(),
            propagation_settings: crate::engine::propagation::PropagationSettings::default(),
            ambient_noise_config: AmbientNoiseConfig::default(),
            snr_marginal_db: 10.0,
            source_system: None,
            target_system: None,
        };
        let root = tempfile::tempdir().expect("unique NLCD test cache");
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        let mut warmed = HashSet::new();
        let (sites, missing_tiles, no_data) =
            candidate_sites(&request, &manager, &AtomicU64::new(ACTIVE), &mut warmed).unwrap();
        assert_eq!(sites.len(), 2);
        assert!(missing_tiles > 0);
        assert_eq!(no_data, 0);
        request.candidate_mode = RepeaterCandidateMode::Supplied(vec![SuppliedRepeaterCandidate {
            id: "missing-forest".into(),
            lat: 47.015,
            lon: -122.0,
            provenance: "user supplied".into(),
        }]);
        let (supplied, missing, no_data) =
            candidate_sites(&request, &manager, &AtomicU64::new(ACTIVE), &mut warmed).unwrap();
        assert_eq!(supplied.len(), 2);
        assert_eq!(missing, 1);
        assert_eq!(no_data, 0);
    }
}
