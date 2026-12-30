//! Siting portfolios. Only preparation accesses rasters or runs RF models.
//! Immutable sparse rows and link budgets can then serve many constraint edits.
mod prepare;
mod solver;
#[cfg(test)]
mod tests;
mod verification;

use crate::{
    analysis::jobs::CancellationToken, graph::models::NodeProfile,
    repeater_path::RepeaterExclusionPolygon,
};
pub use prepare::{Resources, prepare};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier {
    pub height_m: f64,
    #[serde(default)]
    pub azimuth_deg: Option<f64>,
    pub cost: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub id: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub configurations: Vec<Tier>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Facility {
    pub lat: f64,
    pub lon: f64,
    pub weight: f64,
    #[serde(default)]
    pub baseline_db: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    /// Latitude, longitude in WGS84. An empty polygon uses the network extent.
    pub polygon: Vec<(f64, f64)>,
    pub facilities: Vec<Facility>,
    pub population: bool,
    pub subtract_existing: bool,
    pub demand_count: usize,
    pub candidate_count: usize,
    pub inventory: Vec<Inventory>,
    pub inventory_nodes: Vec<u32>,
    pub configurations: Vec<Tier>,
    pub exclusions: Vec<RepeaterExclusionPolygon>,
    pub excluded_classes: Vec<u8>,
    pub system_id: Option<String>,
    pub minimum_margin_db: f64,
    pub link_margin_db: f64,
    pub range_m: f64,
    pub max_link_m: f64,
    pub constraints: Constraints,
}
impl Default for Request {
    fn default() -> Self {
        Self {
            polygon: vec![],
            facilities: vec![],
            population: false,
            subtract_existing: true,
            demand_count: 2000,
            candidate_count: 100,
            inventory: vec![],
            inventory_nodes: vec![],
            configurations: vec![Tier {
                height_m: 10.,
                azimuth_deg: None,
                cost: 1.,
            }],
            exclusions: vec![],
            excluded_classes: vec![],
            system_id: None,
            minimum_margin_db: 0.,
            link_margin_db: 3.,
            range_m: 5000.,
            max_link_m: 20000.,
            constraints: Default::default(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Constraints {
    pub max_sites: usize,
    pub budget: f64,
    pub spacing_m: f64,
    pub max_hops: usize,
    pub redundancy_bonus: f64,
    pub pin: Vec<String>,
    pub ban: Vec<String>,
}
impl Default for Constraints {
    fn default() -> Self {
        Self {
            max_sites: 5,
            budget: 1e9,
            spacing_m: 250.,
            max_hops: 5,
            redundancy_bonus: 0.25,
            pin: vec![],
            ban: vec![],
        }
    }
}

#[derive(Clone, Debug)]
struct Demand {
    position: (f64, f64),
    weight: f64,
    area_km2: f64,
    people: f64,
    baseline_db: Option<f64>,
}
type Mask = Vec<u64>;
#[derive(Default, Clone, Debug)]
struct Row {
    // Decibel tenths for display. Threshold comparisons precede quantization.
    sparse: Vec<(u16, i16)>,
    covered: Mask,
    strong: Mask,
}
impl Row {
    fn empty(n: usize) -> Self {
        Self {
            sparse: vec![],
            covered: vec![0; n.div_ceil(64)],
            strong: vec![0; n.div_ceil(64)],
        }
    }
    fn record(&mut self, j: usize, margin: f64, minimum: f64) {
        if !margin.is_finite() || margin < minimum {
            return;
        }
        self.sparse.push((j as u16, (margin * 10.).round() as i16));
        self.covered[j / 64] |= 1 << (j % 64);
        if margin >= minimum + 10. {
            self.strong[j / 64] |= 1 << (j % 64);
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub id: String,
    pub config: usize,
    pub cost: f64,
    pub node: NodeProfile,
}
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Link {
    pub a: usize,
    pub b: usize,
    pub forward_db: f64,
    pub reverse_db: f64,
}
pub struct Prepared {
    demand: Vec<Demand>,
    pub sites: Vec<Candidate>,
    roots: usize,
    links: Vec<Link>,
    adj: Vec<Vec<usize>>,
    rows: Vec<Row>,
    baseline: Mask,
    resolution_m: f64,
    preparation_ms: f64,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct Score {
    pub covered: f64,
    pub backup: f64,
    pub strong: f64,
    pub cost: f64,
    pub hops: usize,
    pub worst_loss: f64,
    pub area_km2: f64,
    pub people: f64,
}
#[derive(Debug, Serialize)]
pub struct Contribution {
    pub index: usize,
    pub unique_km2: f64,
    pub unique_people: f64,
    pub backup_weight: f64,
    pub bridge: bool,
    pub lost_without_site: f64,
}
#[derive(Debug, Serialize)]
pub struct Portfolio {
    pub objective: String,
    pub sites: Vec<Contribution>,
    pub links: Vec<Link>,
    pub after: Score,
    pub added_weight: f64,
    pub added_km2: f64,
    pub added_people: f64,
    pub gained: Vec<(f64, f64)>,
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub before: Score,
    pub portfolios: Vec<Portfolio>,
    pub demand_count: usize,
    pub candidate_configurations: usize,
    pub backbone_links: usize,
    pub resolution_m: f64,
    pub preparation_ms: f64,
    pub solver_ms: f64,
    pub verification_ms: f64,
}
fn check(cancel: &CancellationToken) -> Result<(), String> {
    cancel.check().map_err(|e| e.to_string())
}

/// Parse a compact site list. File reading and this parser run on the worker.
pub fn inventory_csv(input: &[u8]) -> Result<Vec<Inventory>, String> {
    if input.len() > 1_048_576 {
        return Err("Inventory exceeds 1 MiB.".into());
    }
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(input);
    let mut result = vec![];
    for item in reader.deserialize() {
        if result.len() == 500 {
            return Err("Inventory exceeds 500 rows.".into());
        }
        result.push(item.map_err(|e| format!("Expected id,lat,lon inventory columns. {e}"))?);
    }
    if result.is_empty() {
        return Err("No inventory rows.".into());
    }
    Ok(result)
}

impl Prepared {
    pub fn candidates(&self) -> &[Candidate] {
        &self.sites[self.roots..]
    }
    /// Add all configurations in a verified selection, reserving every
    /// ID before the first edit so exhaustion cannot leave a partial plan.
    pub fn apply(
        &self,
        mesh: &mut crate::graph::routing::MeshNetwork,
        portfolio: &Portfolio,
    ) -> Result<Vec<NodeProfile>, String> {
        let mut nodes = portfolio
            .sites
            .iter()
            .map(|s| {
                self.sites
                    .get(s.index)
                    .filter(|_| s.index >= self.roots)
                    .map(|c| c.node.clone())
                    .ok_or("Invalid portfolio index.")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ids = mesh.reserve_node_ids(nodes.len())?;
        for (id, node) in ids.into_iter().zip(&mut nodes) {
            node.id = id;
            mesh.add_node(node.clone());
        }
        mesh.clear_links();
        mesh.network_link_cache = None;
        Ok(nodes)
    }

    pub fn export(&self, report: &Report) -> Result<serde_json::Value, String> {
        let mut value = serde_json::to_value(report).map_err(|e| e.to_string())?;
        value["schema_version"] = serde_json::json!("1.0");
        value["locations"]=serde_json::Value::Array(self.sites.iter().enumerate().map(|(index,c)|serde_json::json!({
            "id":c.id,"index":index,"existing":index<self.roots,"config":c.config,"cost":c.cost,"lat":c.node.lat,"lon":c.node.lon,
            "height_m":c.node.antenna_height_agl,"azimuth_deg":c.node.antenna_azimuth_deg
        })).collect());
        value["summary"] = serde_json::json!(format!(
            "{} portfolios from {} configurations. {:.1} ms preparation, {:.1} ms search and {:.1} ms verification.",
            report.portfolios.len(),
            report.candidate_configurations,
            report.preparation_ms,
            report.solver_ms,
            report.verification_ms
        ));
        Ok(value)
    }
}
