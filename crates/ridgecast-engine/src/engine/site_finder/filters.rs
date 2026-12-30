use super::grid::latlon_to_hex_global;
use std::sync::Arc;

/// Coverage the network already provides, binned onto the global hex grid so a
/// scan can skip sample points that are already served.
#[derive(Clone)]
pub struct ExistingCoverageFilter {
    pub map: std::collections::HashMap<(i32, i32), f32>,
    pub resolution_m: f64,
    pub cutoff_db: f64,
}

impl ExistingCoverageFilter {
    /// Bins `(lat, lon, snr_db)` coverage samples onto the global grid at
    /// `resolution_m`, keeping the strongest SNR in each cell.
    pub fn from_points(points: &[(f64, f64, f32)], resolution_m: f64, cutoff_db: f64) -> Self {
        let mut map = std::collections::HashMap::with_capacity(points.len());
        for &(lat, lon, snr) in points {
            let entry = map
                .entry(latlon_to_hex_global(lat, lon, resolution_m))
                .or_insert(f32::NEG_INFINITY);
            *entry = entry.max(snr);
        }
        Self {
            map,
            resolution_m,
            cutoff_db,
        }
    }
}

/// Unbinned existing coverage handed to a scan. Binning a large coverage run
/// is too slow for the UI thread, so the scan's worker builds the filter.
#[derive(Clone)]
pub struct ExistingCoverageSource {
    pub points: Arc<Vec<(f64, f64, f32)>>,
    pub resolution_m: f64,
    pub cutoff_db: f64,
}

impl ExistingCoverageSource {
    pub fn build(&self) -> ExistingCoverageFilter {
        ExistingCoverageFilter::from_points(&self.points, self.resolution_m, self.cutoff_db)
    }
}

/// The coverage-color band at or above which a sample point counts as already
/// served when a scan skips existing coverage. Resolved against the network's
/// own SNR thresholds so it tracks whatever the coverage map shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum ExistingCoverageThreshold {
    Marginal,
    #[default]
    Fair,
    Good,
}

impl ExistingCoverageThreshold {
    pub const ALL: [ExistingCoverageThreshold; 3] = [
        ExistingCoverageThreshold::Marginal,
        ExistingCoverageThreshold::Fair,
        ExistingCoverageThreshold::Good,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExistingCoverageThreshold::Marginal => "Marginal or better",
            ExistingCoverageThreshold::Fair => "Fair or better",
            ExistingCoverageThreshold::Good => "Good only",
        }
    }

    /// The SNR cutoff this band starts at, given the network's thresholds.
    pub fn cutoff_db(self, snr_good: f64, snr_fair: f64, snr_marginal: f64) -> f64 {
        match self {
            ExistingCoverageThreshold::Marginal => snr_marginal,
            ExistingCoverageThreshold::Fair => snr_fair,
            ExistingCoverageThreshold::Good => snr_good,
        }
    }
}

/// Called before terrain preparation for every objective, including explicit
/// child coordinates. Only the surviving extent is preloaded.
pub(super) fn screen_centers(
    input: &super::constraints::PlacementInput,
    assumptions: &mut Option<super::SiteScanAssumptions>,
    points: &mut Option<Vec<(f64, f64)>>,
    bounds: (f64, f64, f64, f64),
    resolution: f64,
    height: f64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<super::constraints::PlacementRules>, String> {
    use super::constraints::{PlacementDecision, PlacementReport, PlacementRules, SiteFacts};
    let saved = assumptions.as_ref().and_then(|s| s.placement.as_ref());
    if !input.settings().active() {
        return if saved.is_some() {
            Err("Placement sources missing. Start a new scan.".into())
        } else {
            Ok(None)
        };
    }
    let rules = PlacementRules::compile(input, cancelled)?;
    if saved.is_some_and(|s| {
        s.digest != rules.digest() || s.input.as_ref().is_some_and(|old| old != input)
    }) || (points.is_some() && saved.is_none())
    {
        return Err(
            "Placement settings or source changed. Start a new scan before refining.".into(),
        );
    }
    let snapshot = assumptions
        .as_mut()
        .ok_or("Placement requires scan assumptions.")?;
    let report = snapshot
        .placement
        .get_or_insert_with(|| PlacementReport::new(input, &rules));
    report.input = Some(input.clone());
    if points.is_none() && !rules.hosts().is_empty() {
        *points = Some(
            rules
                .hosts()
                .iter()
                .copied()
                .filter(|&(lat, lon)| {
                    (bounds.0..=bounds.2).contains(&lon) && (bounds.1..=bounds.3).contains(&lat)
                })
                .collect(),
        );
    }
    let n = points.as_ref().map_or_else(
        || super::count_scan_points(bounds, resolution),
        |v| v.len() as u64,
    );
    if n > 400_000 {
        return Err("Placement is limited to 400,000 candidates. Narrow the scan.".into());
    }
    if let Some(targets) = &snapshot.target_points {
        let directions =
            u64::from(targets.direction.downlink()) + u64::from(targets.direction.uplink());
        if n.saturating_mul(targets.targets.len() as u64)
            .saturating_mul(directions)
            > 400_000
        {
            return Err(
                "Placement exceeds 400,000 directional paths. Use fewer candidates or targets."
                    .into(),
            );
        }
    }
    rules.validate_work(n as usize)?;
    let points = points.get_or_insert_with(|| super::scan_points_for_bounds(bounds, resolution));
    let missing = rules.unavailable_scan_inputs();
    points.retain(|&(lat, lon)| {
        if cancelled() {
            return false;
        }
        if let Some(reason) = rules.cheap_rejection(&SiteFacts::new(lat, lon, height)) {
            return report.record(PlacementDecision::Rejected(reason));
        }
        if !missing.is_empty() {
            return report.record(PlacementDecision::NeedsReview(missing.clone()));
        }
        true
    });
    if cancelled() {
        return Err("Placement cancelled.".into());
    }
    Ok(Some(rules))
}
