//! Authored analysis inputs, independent of disposable RF link calculations.
use super::{disjoint::DisjointMode, routing::RouteObjective, sweep::ServiceDirection};
use crate::graph::models::NodeId;

/// A single authored perturbation of a named reference. Units travel with
/// the value in exports. There is no cross product of assumptions.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct AssumptionCase {
    pub name: String,
    pub source: String,
    pub rationale: String,
    pub change: Change,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    MinimumMarginDb(f64),
    NoiseFigureDb { site: NodeId, value: f64 },
    HeightM { site: NodeId, value: f64 },
    AllowEndpointTransit,
    SiteOutage(NodeId),
}

/// Serde `skip_serializing_if` helper: omits the authored-link list from saved networks when
/// empty, so files without assumptions stay unchanged.
pub fn authored_links_empty(inputs: &std::sync::Arc<Vec<DirectedLinkAssumption>>) -> bool {
    inputs.is_empty()
}

/// Which sites count toward service for a proposed build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceObjective {
    Local,
    HubConnected,
}

impl ServiceObjective {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "Local service (no hub required)",
            Self::HubConnected => "Connected service (any active hub per direction)",
        }
    }
}

/// Saved defaults for network analyses. Missing fields take `Default` values, so older files
/// keep loading.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AnalysisProfile {
    /// Schema version; `validate` accepts only 1.
    pub version: u32,
    pub name: String,
    /// Fade margin in dB a link needs to count as usable; 0 means any link that closes.
    pub minimum_margin_db: f64,
    pub direction: ServiceDirection,
    pub objective: RouteObjective,
    pub disjoint_mode: DisjointMode,
    /// Network-wide nominal PHY rate in bit/s; `None` means unknown.
    pub phy_rate_bps: Option<f64>,
    /// Uniform per-hop delay in ms; `None` means unknown (distinct from a genuine 0).
    pub latency_ms_per_hop: Option<f32>,
    pub exact_contention: bool,
    pub sweep_articulation_only: bool,
    pub candidate_weights: CandidateWeights,
}

impl Default for AnalysisProfile {
    fn default() -> Self {
        Self {
            version: 1,
            name: "Network assumptions".into(),
            minimum_margin_db: 0.0,
            direction: ServiceDirection::TwoWay,
            objective: RouteObjective::FewestHops,
            disjoint_mode: DisjointMode::Node,
            phy_rate_bps: None,
            latency_ms_per_hop: None,
            exact_contention: false,
            sweep_articulation_only: false,
            candidate_weights: CandidateWeights::default(),
        }
    }
}

/// Relative importance of each factor when ranking candidate nodes. Non-negative; all 1.0 by
/// default, so every factor counts equally.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CandidateWeights {
    pub coverage: f64,
    pub population: f64,
    pub resilience: f64,
    pub routes: f64,
    pub facilities: f64,
}
impl Default for CandidateWeights {
    fn default() -> Self {
        Self {
            coverage: 1.0,
            population: 1.0,
            resilience: 1.0,
            routes: 1.0,
            facilities: 1.0,
        }
    }
}

/// Authored assumptions for one directed node pair (source to target); the reverse direction
/// needs its own entry. Stored with the network, not derived from RF results.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DirectedLinkAssumption {
    pub source_id: NodeId,
    pub target_id: NodeId,
    /// Contention channel label chosen by the author; not an RF frequency.
    pub channel_id: Option<String>,
    /// Radio names are local to their node. The builder scopes them by ID.
    pub radio_id_from: Option<String>,
    pub radio_id_to: Option<String>,
    /// Zero explicitly means unknown; absence falls back to the global rate.
    pub phy_rate_bps: Option<f64>,
    /// An absent delay falls back to the global model; zero is a genuine cost.
    pub latency_ms: Option<f32>,
    pub latency_provenance: Option<String>,
}

impl DirectedLinkAssumption {
    /// Rejects self-links, bad rates or delays, and empty or over-long labels. Run on
    /// user-authored or imported data before it is stored.
    pub fn validate(&self) -> Result<(), String> {
        if self.source_id == self.target_id {
            return Err("a link assumption needs two different nodes".into());
        }
        validate_rate(self.phy_rate_bps)?;
        validate_latency(self.latency_ms)?;
        for label in [
            &self.channel_id,
            &self.radio_id_from,
            &self.radio_id_to,
            &self.latency_provenance,
        ]
        .into_iter()
        .flatten()
        {
            if label.trim().is_empty() || label.len() > 256 {
                return Err("analysis labels must contain 1..256 bytes".into());
            }
        }
        Ok(())
    }
}
/// Accepts `None` or a finite rate in bit/s that is zero (unknown) or positive.
pub fn validate_rate(rate: Option<f64>) -> Result<(), String> {
    if rate.is_some_and(|v| !v.is_finite() || v < 0.0) {
        Err("PHY rate must be finite and nonnegative, in bit/s; zero means unknown".into())
    } else {
        Ok(())
    }
}
/// Accepts `None` or a finite delay in ms that is zero or positive.
pub fn validate_latency(delay: Option<f32>) -> Result<(), String> {
    if delay.is_some_and(|v| !v.is_finite() || v < 0.0) {
        Err("latency must be finite and nonnegative, in ms; omit for unknown".into())
    } else {
        Ok(())
    }
}
impl AnalysisProfile {
    /// Checks the version, margin, rate, delay and weights; the error text is user-facing.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported analysis profile version {}",
                self.version
            ));
        }
        if !self.minimum_margin_db.is_finite() {
            return Err("minimum margin must be finite".into());
        }
        validate_rate(self.phy_rate_bps)?;
        validate_latency(self.latency_ms_per_hop)?;
        let w = self.candidate_weights;
        if [
            w.coverage,
            w.population,
            w.resilience,
            w.routes,
            w.facilities,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err("candidate weights must be finite and nonnegative".into());
        }
        Ok(())
    }
}
