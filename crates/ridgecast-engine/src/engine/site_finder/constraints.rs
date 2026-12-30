//! Immutable, worker-built placement rules. A rule decision applies only to
//! the supplied coordinate and installation, never to descendants of a cell.
use crate::analysis::areas::PlacementArea;
use crate::engine::terrain::{ElevationSource, TerrainManager};
use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

type Position = (f64, f64);
type Layer = Arc<Vec<VectorFeature>>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlacementSettings {
    pub include: Option<String>,
    pub exclude: Option<String>,
    /// A user-designated inventory of willing host locations.
    pub hosts: Option<String>,
    pub require_permission: bool,
    pub roads: Option<String>,
    pub max_access_m: Option<f64>,
    pub max_slope_deg: Option<f64>,
    pub max_height_m: Option<f64>,
    pub cost_per_site: Option<f64>,
    pub budget: Option<f64>,
    pub kits: Option<u32>,
}

impl PlacementSettings {
    pub fn active(&self) -> bool {
        self != &Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        for id in [&self.include, &self.exclude, &self.hosts, &self.roads]
            .into_iter()
            .flatten()
        {
            if id.is_empty() || id.len() > 1024 {
                return Err("Invalid placement layer ID.".into());
            }
        }
        if [
            self.max_access_m,
            self.max_slope_deg,
            self.max_height_m,
            self.cost_per_site,
            self.budget,
        ]
        .into_iter()
        .flatten()
        .any(|x| !x.is_finite() || x < 0.)
            || self.max_slope_deg.is_some_and(|x| x > 90.)
        {
            return Err(
                "Placement limits must be finite and nonnegative, with slope at most 90°.".into(),
            );
        }
        Ok(())
    }
}

/// Only Arc handles cross the UI boundary. Equality compares revisions, never
/// vertices, so a relink invalidates a pin even under the same layer ID.
#[derive(Clone, Debug, Default)]
pub struct PlacementInput {
    settings: PlacementSettings,
    layers: [Option<Layer>; 4],
}
impl PartialEq for PlacementInput {
    fn eq(&self, other: &Self) -> bool {
        self.settings == other.settings
            && self
                .layers
                .iter()
                .zip(&other.layers)
                .all(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                })
    }
}
impl PlacementInput {
    pub fn capture(
        settings: &PlacementSettings,
        overlays: &[VectorOverlay],
    ) -> Result<Self, String> {
        settings.validate()?;
        let lookup = |id: &Option<String>| -> Result<Option<Layer>, String> {
            let Some(id) = id else { return Ok(None) };
            let mut matches = overlays.iter().filter(|l| &l.id == id);
            let Some(layer) = matches.next().filter(|l| {
                l.load_error.is_none() && !l.features.is_empty() && matches.next().is_none()
            }) else {
                return Err("A placement layer is missing, ambiguous or unreadable. Relink or select a layer.".into());
            };
            Ok(Some(layer.features.clone()))
        };
        Ok(Self {
            settings: settings.clone(),
            layers: [
                lookup(&settings.include)?,
                lookup(&settings.exclude)?,
                lookup(&settings.hosts)?,
                lookup(&settings.roads)?,
            ],
        })
    }

    /// Explicit worker-side estimate. The desktop and MCP preflight leave this
    /// pending so they never traverse feature arrays on a presentation thread.
    pub(crate) fn estimated_hosts(&self, bounds: (f64, f64, f64, f64)) -> Option<u64> {
        let layer = self.layers[2].as_ref()?;
        let mut points = Vec::new();
        for feature in layer.iter().take(100_000) {
            if let VectorGeometry::Point { lat, lon } = feature.geometry
                && (bounds.0..=bounds.2).contains(&lon)
                && (bounds.1..=bounds.3).contains(&lat)
            {
                points.push((lat, lon));
                if points.len() > 4096 {
                    break;
                }
            }
        }
        points.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        points.dedup();
        Some(points.len() as u64)
    }
    pub fn settings(&self) -> &PlacementSettings {
        &self.settings
    }
    pub fn current(&self, settings: &PlacementSettings, overlays: &[VectorOverlay]) -> bool {
        Self::capture(settings, overlays).is_ok_and(|other| *self == other)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SiteFacts {
    pub lat: f64,
    pub lon: f64,
    pub height_m: f64,
    pub slope_deg: Option<f64>,
    pub access_m: Option<f64>,
    pub installation_cost: Option<f64>,
    pub permission: Option<bool>,
}
impl SiteFacts {
    pub fn new(lat: f64, lon: f64, height_m: f64) -> Self {
        Self {
            lat,
            lon,
            height_m,
            slope_deg: None,
            access_m: None,
            installation_cost: None,
            permission: None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum PlacementDecision {
    Accepted(&'static str),
    Rejected(&'static str),
    NeedsReview(Vec<&'static str>),
}
impl PlacementDecision {
    pub fn accepted(&self) -> bool {
        matches!(self, Self::Accepted(_))
    }
    pub fn reason(&self) -> String {
        match self {
            Self::Accepted(s) | Self::Rejected(s) => s.to_string(),
            Self::NeedsReview(reasons) => format!("Needs review: {}", reasons.join(", ")),
        }
    }
}

/// Configuration is a seqlock (odd while updating). Data versions are
/// monotonic counters, so odd data versions are valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementTerrain {
    pub configuration: u64,
    pub data: u64,
    pub deletion: u64,
}
impl PlacementTerrain {
    pub const CHANGED: &'static str =
        "Terrain data or providers changed during placement verification. Check again.";
    pub fn capture(manager: &TerrainManager) -> Result<Self, String> {
        let read = || Self {
            configuration: manager.configuration_revision(),
            data: manager.terrain_data_version(),
            deletion: manager.scene_deletion_revision(),
        };
        let first = read();
        if !first.configuration.is_multiple_of(2) || read() != first {
            return Err(Self::CHANGED.into());
        }
        Ok(first)
    }

    pub fn current(self, manager: &TerrainManager) -> bool {
        Self::capture(manager) == Ok(self)
    }
}

/// C3/C4 and search workers can bind a decision to the same immutable
/// rule digest and terrain versions. Compare versions on the same manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementReceipt {
    pub digest: [u8; 32],
    pub terrain: PlacementTerrain,
}
impl PlacementReceipt {
    pub fn current(self, manager: &TerrainManager) -> bool {
        self.terrain.current(manager)
    }
}

pub struct PlacementRules {
    settings: PlacementSettings,
    digest: [u8; 32],
    include: Option<PlacementArea>,
    exclude: Option<PlacementArea>,
    hosts: Vec<Position>,
    roads: Vec<(Position, Position)>,
    work: usize,
}

fn valid((lat, lon): Position) -> bool {
    (-85.0..=85.).contains(&lat) && (-180.0..=180.).contains(&lon)
}

impl PlacementRules {
    pub fn compile(input: &PlacementInput, cancelled: &dyn Fn() -> bool) -> Result<Self, String> {
        let settings = input.settings.clone();
        settings.validate()?;
        let mut hash = Sha256::new();
        hash.update(b"ridgecast-placement-v1");
        serde_json::to_writer(&mut hash, &settings).map_err(|e| e.to_string())?;
        let mut hosts = Vec::new();
        let mut roads = Vec::new();
        let mut work = 1;
        for (role, layer) in input.layers.iter().enumerate() {
            if cancelled() {
                return Err("Placement cancelled.".into());
            }
            let Some(layer) = layer else { continue };
            if layer.len() > 100_000 {
                return Err("Simplify the placement layer.".into());
            }
            let mut remaining: usize = if role == 2 { 4096 } else { 1024 };
            for feature in layer.iter() {
                if cancelled() {
                    return Err("Placement cancelled.".into());
                }
                let mut take = |n| {
                    remaining = remaining.checked_sub(n).ok_or("Placement layers allow 4,096 hosts or 1,024 polygon or road vertices each.")?;
                    Ok::<_, String>(())
                };
                match (&feature.geometry, role) {
                    (VectorGeometry::Point { lat, lon }, 2) => {
                        take(1)?;
                        if !valid((*lat, *lon)) {
                            return Err("Invalid willing host point.".into());
                        }
                        hosts.push((*lat, *lon));
                    }
                    (VectorGeometry::LineString { points }, 3) => {
                        take(points.len())?;
                        if points.len() < 2 || !points.iter().copied().all(valid) {
                            return Err("Invalid access line.".into());
                        }
                        roads.extend(points.windows(2).map(|w| (w[0], w[1])));
                        work += points.len();
                    }
                    (
                        VectorGeometry::Polygon {
                            exterior,
                            interiors,
                        },
                        0 | 1,
                    ) => {
                        take(exterior.len())?;
                        if interiors.len() > 1024 {
                            return Err("Too many placement holes.".into());
                        }
                        work += exterior.len();
                        for hole in interiors {
                            take(hole.len())?;
                            work += hole.len();
                        }
                    }
                    _ => continue,
                }
                hash.update([role as u8]);
                serde_json::to_writer(&mut hash, &feature.geometry).map_err(|e| e.to_string())?;
            }
        }
        if settings.hosts.is_some() && hosts.is_empty() {
            return Err("Choose a layer containing willing host points.".into());
        }
        if settings.roads.is_some() && roads.is_empty() {
            return Err("Choose a layer containing access lines.".into());
        }
        hosts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        hosts.dedup();
        let area = |i: usize| {
            input.layers[i]
                .as_ref()
                .map(|l| PlacementArea::build(l, cancelled))
                .transpose()
        };
        Ok(Self {
            settings,
            digest: hash.finalize().into(),
            include: area(0)?,
            exclude: area(1)?,
            hosts,
            roads,
            work,
        })
    }
    pub fn receipt(&self, manager: &TerrainManager) -> Result<PlacementReceipt, String> {
        Ok(PlacementReceipt {
            digest: self.digest,
            terrain: PlacementTerrain::capture(manager)?,
        })
    }
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
    pub fn hosts(&self) -> &[Position] {
        &self.hosts
    }
    /// Conservatively budget three polygon visits per candidate (center,
    /// pre-slope gate and final location) even when both positions coincide.
    pub fn validate_work(&self, count: usize) -> Result<(), String> {
        if count.saturating_mul(self.work).saturating_mul(3) > 20_000_000 {
            return Err("Placement exceeds 20 million candidate/vertex checks. Narrow the area or simplify the layer.".into());
        }
        Ok(())
    }

    fn installation_cost(&self, site: &SiteFacts) -> Option<f64> {
        // A supplied but invalid price is unknown, even when a default exists.
        site.installation_cost
            .or(self.settings.cost_per_site)
            .filter(|cost| cost.is_finite() && *cost >= 0.)
    }

    pub(super) fn cheap_rejection(&self, site: &SiteFacts) -> Option<&'static str> {
        let (lat, lon) = (site.lat, site.lon);
        if !valid((lat, lon)) {
            return Some("Invalid placement coordinate");
        }
        if self
            .exclude
            .as_ref()
            .is_some_and(|area| area.contains(lat, lon, true))
        {
            return Some("Excluded polygon");
        }
        if self
            .include
            .as_ref()
            .is_some_and(|area| !area.contains(lat, lon, false))
        {
            return Some("Outside permitted area or in a hole");
        }
        if !self.hosts.is_empty()
            && self
                .hosts
                .binary_search_by(|p| {
                    p.partial_cmp(&(lat, lon))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .is_err()
        {
            return Some("Not a willing host point");
        }
        if site.permission == Some(false) {
            return Some("Permission denied");
        }
        if self.settings.kits == Some(0) {
            return Some("No kits available");
        }
        if self
            .settings
            .max_height_m
            .is_some_and(|limit| site.height_m > limit)
        {
            return Some("Height limit exceeded");
        }
        if let (Some(cost), Some(limit)) = (self.installation_cost(site), self.settings.budget)
            && cost > limit
        {
            return Some("Installation budget exceeded");
        }
        None
    }

    /// In a scan the only permission, cost and access inputs are the
    /// selected sources. Direct C3/C4 callers can supply per-site facts.
    pub(super) fn unavailable_scan_inputs(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.settings.require_permission && self.hosts.is_empty() {
            missing.push("permission unverified");
        }
        if self.settings.budget.is_some() && self.settings.cost_per_site.is_none() {
            missing.push("installation cost unavailable");
        }
        if self.settings.max_access_m.is_some() && self.roads.is_empty() {
            missing.push("access distance unavailable");
        }
        missing
    }
    pub fn evaluate(&self, site: &SiteFacts) -> PlacementDecision {
        use PlacementDecision::*;
        if let Some(reason) = self.cheap_rejection(site) {
            return Rejected(reason);
        }
        let mut missing = Vec::new();
        if self.settings.require_permission
            && self.hosts.is_empty()
            && site.permission != Some(true)
        {
            missing.push("permission unverified");
        }
        if !site.height_m.is_finite() || site.height_m < 0. {
            missing.push("height unavailable");
        }
        if self.settings.budget.is_some() && self.installation_cost(site).is_none() {
            missing.push("installation cost unavailable");
        }
        if let Some(limit) = self.settings.max_access_m {
            match site.access_m.or_else(|| self.access_distance(site)) {
                Some(d) if d.is_finite() && d >= 0. => {
                    if d > limit {
                        return Rejected("Access distance exceeded");
                    }
                }
                _ => missing.push("access distance unavailable"),
            }
        }
        if let Some(limit) = self.settings.max_slope_deg {
            match site.slope_deg {
                Some(s) if (0.0..=90.).contains(&s) => {
                    if s > limit {
                        return Rejected("Slope limit exceeded");
                    }
                }
                _ => missing.push("slope unavailable"),
            }
        }
        if !missing.is_empty() {
            NeedsReview(missing)
        } else if !self.hosts.is_empty() || site.permission == Some(true) {
            Accepted("Passed placement rules at a declared willing host")
        } else {
            Accepted("Passed modeled limits. Permission unverified")
        }
    }

    /// The cheapest hard predicates run before any terrain access. Never use
    /// the terrain manager's fallback zero as slope evidence.
    pub fn terrain_facts(&self, mut site: SiteFacts, terrain: &TerrainManager) -> SiteFacts {
        if self.settings.max_slope_deg.is_some() && self.cheap_rejection(&site).is_none() {
            let dy = 30. / 111_320.;
            let dx = dy / site.lat.to_radians().cos();
            let sample = |lat, lon: f64| {
                let v = terrain
                    .get_elevation_sample_cached_worker(lat, (lon + 180.).rem_euclid(360.) - 180.);
                (!matches!(v.source, ElevationSource::Fallback)).then_some(v.elevation_m)
            };
            site.slope_deg = (|| {
                let x = sample(site.lat, site.lon + dx)? - sample(site.lat, site.lon - dx)?;
                let y = sample(site.lat + dy, site.lon)? - sample(site.lat - dy, site.lon)?;
                Some((x.hypot(y) / 60.).atan().to_degrees())
            })();
        }
        site
    }

    /// Local ground distance to the closest point on an access segment.
    fn access_distance(&self, site: &SiteFacts) -> Option<f64> {
        let wrap = |d: f64| (d + 180.).rem_euclid(360.) - 180.;
        let x_scale = site.lat.to_radians().cos();
        self.roads
            .iter()
            .map(|&(a, b)| {
                let (x, y) = (wrap(a.1 - site.lon) * x_scale, a.0 - site.lat);
                let (dx, dy) = (wrap(b.1 - a.1) * x_scale, b.0 - a.0);
                let t =
                    (-(x * dx + y * dy) / (dx * dx + dy * dy).max(f64::MIN_POSITIVE)).clamp(0., 1.);
                (x + t * dx).hypot(y + t * dy) * 111_320.
            })
            .min_by(f64::total_cmp)
    }

    pub fn evaluate_group(&self, sites: &[SiteFacts]) -> PlacementDecision {
        use PlacementDecision::*;
        if self
            .settings
            .kits
            .is_some_and(|max| sites.len() > max as usize)
        {
            return Rejected("Kit budget exceeded");
        }
        // Compensated summation plus one representable step at the budget
        // absorbs 0.10 + 0.10 + 0.10 without an absolute currency tolerance.
        let mut total = 0.;
        let mut rounding = 0.;
        let mut missing = Vec::new();
        let mut unverified = false;
        for site in sites {
            match self.evaluate(site) {
                rejected @ Rejected(_) => return rejected,
                NeedsReview(reasons) => {
                    for reason in reasons {
                        if !missing.contains(&reason) {
                            missing.push(reason);
                        }
                    }
                }
                Accepted(_) => unverified |= self.hosts.is_empty() && site.permission != Some(true),
            }
            if let Some(cost) = self.installation_cost(site) {
                let corrected = cost - rounding;
                let sum = total + corrected;
                rounding = (sum - total) - corrected;
                total = sum;
            }
        }
        if self
            .settings
            .budget
            .is_some_and(|limit| !total.is_finite() || total > limit.next_up())
        {
            return Rejected("Combined installation budget exceeded");
        }
        if !missing.is_empty() {
            NeedsReview(missing)
        } else if unverified {
            Accepted("Within placement and kit limits. Permission unverified")
        } else {
            Accepted("Within placement and kit limits")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlacementReport {
    pub schema: u8,
    pub settings: PlacementSettings,
    pub digest: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain: Option<PlacementTerrain>,
    pub accepted: usize,
    pub rejected: usize,
    pub needs_review: usize,
    pub reasons: BTreeMap<String, usize>,
    #[serde(skip)]
    pub input: Option<PlacementInput>,
}
impl PlacementReport {
    pub fn new(input: &PlacementInput, rules: &PlacementRules) -> Self {
        Self {
            schema: 1,
            settings: input.settings.clone(),
            digest: rules.digest(),
            terrain: None,
            accepted: 0,
            rejected: 0,
            needs_review: 0,
            reasons: BTreeMap::new(),
            input: Some(input.clone()),
        }
    }
    pub fn terrain_current(&self, manager: &TerrainManager) -> bool {
        self.settings.max_slope_deg.is_none()
            || self
                .terrain
                .is_some_and(|revision| revision.current(manager))
    }

    pub fn record(&mut self, decision: PlacementDecision) -> bool {
        match &decision {
            PlacementDecision::Accepted(_) => self.accepted += 1,
            PlacementDecision::Rejected(_) => self.rejected += 1,
            PlacementDecision::NeedsReview(_) => self.needs_review += 1,
        }
        *self.reasons.entry(decision.reason()).or_default() += 1;
        decision.accepted()
    }
    pub fn summary(&self) -> String {
        let prefix = if self.accepted == 0 {
            "No feasible placement. "
        } else {
            ""
        };
        let reasons = self
            .reasons
            .iter()
            .map(|(reason, n)| format!("{reason} ({n})"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{prefix}{} passed, {} rejected, {} need review. {reasons}",
            self.accepted, self.rejected, self.needs_review
        )
    }
}
