//! Screen only the authored proposals. A selection is never permission evidence.
use super::{AnalysisError, CancellationToken, Exclusion, MeshNetwork, NodeId, invalid_host};
use crate::engine::{
    site_finder::constraints::{
        PlacementDecision, PlacementInput, PlacementReceipt, PlacementRules, PlacementSettings,
        PlacementTerrain, SiteFacts,
    },
    terrain::TerrainManager,
};
use crate::vector_layers::VectorOverlay;

/// Worker inputs for checking the same immutable network used to calculate RF.
/// The mesh may be a projection retaining the original nodes and systems.
pub struct PlacementStudy<'a> {
    pub mesh: &'a MeshNetwork,
    pub input: &'a PlacementInput,
    pub terrain: &'a TerrainManager,
}

/// A screening result describes eligibility under these limits only. It
/// cannot replace independent propagation or actual host confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementStatus {
    Eligible,
    Excluded,
    NeedsReview,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct OptionDecision {
    pub sites: Vec<NodeId>,
    pub status: PlacementStatus,
    pub reason: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PlacementEvidence {
    pub id: NodeId,
    pub height_m: f64,
    pub slope_deg: Option<f64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct BuildPlacement {
    pub schema: u8,
    pub settings: PlacementSettings,
    pub receipt: PlacementReceipt,
    /// Singles eligible under modeled rules. A pair has its own decision.
    pub eligible_ids: Vec<NodeId>,
    /// Only declared willing host point matches supply permission in this adapter.
    pub eligible_sites_match_hosts: bool,
    pub evidence: Vec<PlacementEvidence>,
    pub decisions: Vec<OptionDecision>,
    /// Retain immutable layer handles for later validation. Never export geometry.
    #[serde(skip)]
    input: PlacementInput,
}

impl BuildPlacement {
    pub fn input(&self) -> &PlacementInput {
        &self.input
    }

    pub fn current(
        &self,
        settings: &PlacementSettings,
        layers: &[VectorOverlay],
        terrain: &TerrainManager,
    ) -> bool {
        self.input.current(settings, layers) && self.receipt.current(terrain)
    }

    pub fn check_terrain(&self, terrain: &TerrainManager) -> Result<(), AnalysisError> {
        if !self.receipt.current(terrain) {
            return Err(AnalysisError::MissingData(PlacementTerrain::CHANGED.into()));
        }
        Ok(())
    }

    pub(super) fn exclusions(&self) -> Vec<Exclusion> {
        self.decisions
            .iter()
            .filter(|d| d.status != PlacementStatus::Eligible)
            .map(|d| Exclusion {
                sites: d.sites.clone(),
                reason: d.reason.clone(),
            })
            .collect()
    }

    fn record(&mut self, sites: Vec<NodeId>, decision: PlacementDecision) {
        let status = match decision {
            PlacementDecision::Accepted(_) => PlacementStatus::Eligible,
            PlacementDecision::Rejected(_) => PlacementStatus::Excluded,
            PlacementDecision::NeedsReview(_) => PlacementStatus::NeedsReview,
        };
        if status == PlacementStatus::Eligible && sites.len() == 1 {
            self.eligible_ids.push(sites[0]);
        }
        self.decisions.push(OptionDecision {
            sites,
            status,
            reason: decision.reason(),
        });
    }
}

impl PlacementStudy<'_> {
    /// Called after the budget and unique IDs have been checked, on a worker.
    pub(in crate::analysis) fn screen(
        &self,
        ids: &[NodeId],
        budget: u8,
        cancel: &CancellationToken,
    ) -> Result<BuildPlacement, AnalysisError> {
        self.screen_with_terrain(ids, budget, self.terrain, cancel)
    }

    /// Slope may use a fresh worker view of the same provider files. Keep
    /// the receipt bound to the live manager for later UI acceptance.
    pub(in crate::analysis) fn screen_with_terrain(
        &self,
        ids: &[NodeId],
        budget: u8,
        samples: &TerrainManager,
        cancel: &CancellationToken,
    ) -> Result<BuildPlacement, AnalysisError> {
        cancel.check()?;
        let compiled = PlacementRules::compile(self.input, &|| cancel.is_canceled());
        cancel.check()?;
        let rules = compiled.map_err(AnalysisError::InvalidInput)?;
        let count = ids.len();
        let visits = if budget == 2 { count * count } else { count };
        rules
            .validate_work(visits)
            .map_err(AnalysisError::InvalidInput)?;
        let receipt = rules
            .receipt(self.terrain)
            .map_err(AnalysisError::MissingData)?;
        let mut report = BuildPlacement {
            schema: 1,
            settings: self.input.settings().clone(),
            receipt,
            eligible_ids: Vec::new(),
            eligible_sites_match_hosts: false,
            evidence: Vec::new(),
            decisions: Vec::new(),
            input: self.input.clone(),
        };
        let mut facts = Vec::with_capacity(count);
        for &id in ids {
            cancel.check()?;
            let site = self.mesh.resolve_node(id).ok_or_else(|| invalid_host(id))?;
            let point = SiteFacts::new(site.lat, site.lon, site.antenna_height_agl);
            let point = rules.terrain_facts(point, samples);
            cancel.check()?;
            report.evidence.push(PlacementEvidence {
                id,
                height_m: point.height_m,
                slope_deg: point.slope_deg,
            });
            report.record(vec![id], rules.evaluate(&point));
            facts.push(point);
        }
        if budget == 2 {
            for i in 0..count {
                for j in i + 1..count {
                    cancel.check()?;
                    report.record(
                        vec![ids[i], ids[j]],
                        rules.evaluate_group(&[facts[i], facts[j]]),
                    );
                }
            }
        }
        report.eligible_sites_match_hosts =
            !rules.hosts().is_empty() && !report.eligible_ids.is_empty();
        report.check_terrain(self.terrain)?;
        Ok(report)
    }
}
