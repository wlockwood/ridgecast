//! In-memory annotations for a cold check. Never infer a delivery route
//! from preference order, a catalog rectangle or an old serialized report.
use super::{MAX_SOURCES, Source, health};
use crate::{
    engine::{
        landcover::LandCoverProvider,
        population::PopulationManager,
        terrain::{ElevationSource, RasterBounds},
    },
    offline_task::{Report, Status},
    offline_verification::State,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
    time::SystemTime,
};

#[derive(Clone, Debug)]
pub(super) struct Download {
    path: String,
    digest: String,
    endpoint: String,
    fallback: bool,
}
fn path_id(path: &Path) -> String {
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}
impl Source {
    /// Bounded session receipt. A replaced file cannot inherit the previous host.
    pub(crate) fn record_download(&self, path: &Path, fallback: bool, generation: u64) {
        let Ok(mut file) = std::fs::File::open(path) else {
            return;
        };
        let mut hash = Sha256::new();
        let mut buf = vec![0; 256 * 1024];
        let active = || {
            crate::engine::download_tracker::current_task_active()
                && crate::engine::download_tracker::is_cancel_generation_current(generation)
        };
        while active() {
            match file.read(&mut buf) {
                Ok(0) => {
                    let receipt = Download {
                        path: path_id(path),
                        digest: format!("{:x}", hash.finalize()),
                        endpoint: self.key.endpoint.clone(),
                        fallback,
                    };
                    let mut h = health();
                    if !active() {
                        return;
                    }
                    if h.downloads.len() >= MAX_SOURCES {
                        h.downloads.pop_front();
                    }
                    h.downloads.push_back(receipt);
                    return;
                }
                Ok(n) => hash.update(&buf[..n]),
                Err(_) => return,
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Observations {
    terrain: BTreeSet<(&'static str, Option<u16>, bool)>,
    cover: BTreeSet<(&'static str, u16, u16, bool)>,
    countries: BTreeMap<&'static str, (String, Option<f64>)>,
    downloads: Vec<Download>,
    routes: Vec<String>,
    checked: Option<SystemTime>,
}
impl Observations {
    pub(crate) fn terrain(
        &mut self,
        source: ElevationSource,
        config: &crate::engine::terrain::TerrainManagerConfig,
        fallback: bool,
    ) {
        use ElevationSource::*;
        let metres = match source {
            Us3dep => Some(config.three_dep_target_resolution_m.round() as u16),
            Us3depS3 => Some(10),
            Gedtm30 | Glo30 => Some(30),
            _ => None,
        };
        self.terrain.insert((source.label(), metres, fallback));
    }
    pub(crate) fn cover(&mut self, source: LandCoverProvider, nlcd: bool) {
        use LandCoverProvider::*;
        let (name, res, year) = match source {
            Nlcd2021 => ("NLCD", 30, 2021),
            Nlcd2016Alaska => ("NLCD Alaska", 30, 2016),
            Nlcd2001Hawaii => ("NLCD Hawaii", 30, 2001),
            EsaWorldCover2021V200 => ("ESA WorldCover", 10, 2021),
            CanadaLandCover2020 => ("Canada Land Cover", 30, 2020),
            ModisMcd12q12021 => ("MODIS", 500, 2021),
            ClcplusBackbone2021 => ("CLCplus", 10, 2021),
            ClcplusBackbone2023 => ("CLCplus", 10, 2023),
        };
        self.cover.insert((
            name,
            res,
            year,
            nlcd && !matches!(source, Nlcd2021 | Nlcd2016Alaska | Nlcd2001Hawaii),
        ));
    }
    pub(crate) fn catalog(
        &mut self,
        codes: &BTreeSet<&'static str>,
        population: &PopulationManager,
    ) {
        self.routes = population
            .download_routes()
            .iter()
            .map(|s| {
                let mut label = s.key.endpoint.clone();
                if !s.remaining().is_zero() {
                    label.push_str(" (temporary cooldown)");
                }
                label
            })
            .collect();
        for &country in codes {
            self.countries
                .insert(country, (path_id(&population.country_path(country)), None));
        }
    }
    pub(crate) fn population(&mut self, country: &str, density: f64) {
        if let Some((_, sample)) = self.countries.get_mut(country) {
            sample.get_or_insert(density);
        }
    }
    /// Match session receipts to verified bytes. Only contributing files
    /// belong in a replay manifest, even when other downloads were inspected.
    pub(crate) fn finish(&mut self, files: &mut Vec<crate::offline_verification::ExpectedFile>) {
        files.retain(|file| {
            if file.layer != "population" {
                return true;
            }
            if let Some(receipt) = health()
                .downloads
                .iter()
                .rev()
                .find(|d| d.path == file.path_sha256 && d.digest == file.content_sha256)
            {
                self.downloads.push(receipt.clone());
            }
            self.countries
                .values()
                .any(|(path, density)| *path == file.path_sha256 && density.is_some())
        });
        self.checked = Some(SystemTime::now());
    }
}
pub struct AreaDataRequest<'a> {
    pub report: &'a Report,
}
#[derive(Clone, Debug)]
pub struct LayerAvailability {
    pub dataset: String,
    pub provider: String,
    pub resolution_m: Option<u16>,
    pub vintage: Option<u16>,
    pub coverage_area: RasterBounds,
    pub country: Option<&'static str>,
    pub local: Status,
    pub valid: usize,
    pub requested: usize,
    pub fallback: bool,
    pub routes: Vec<String>,
    pub downloaded: bool,
    pub skipped: bool,
    pub checked_at: Option<SystemTime>,
    /// First usable probe in people/km², never a country total.
    pub sample_density: Option<f64>,
}

/// Worker-side projection of the exact providers used by B3. The layer
/// status describes all requested probes, never the entire bounding box.
pub fn availability_for_area(request: &AreaDataRequest<'_>) -> Vec<LayerAvailability> {
    let report = request.report;
    let obs = &report.observations;
    if obs.checked.is_none() {
        return vec![];
    }
    let Some(evidence) = &report.verification else {
        return vec![];
    };
    let mut result = Vec::new();
    for row in &report.rows {
        if evidence.layers.get(&row.dataset) == Some(&State::Stale) {
            continue;
        }
        let mut base = LayerAvailability {
            dataset: row.dataset.clone(),
            provider: "No sampled source".into(),
            resolution_m: None,
            vintage: None,
            coverage_area: report.bounds,
            country: None,
            local: row.status,
            valid: row.valid_probes,
            requested: row.requested_probes,
            fallback: false,
            routes: vec![],
            downloaded: false,
            skipped: false,
            checked_at: obs.checked,
            sample_density: None,
        };
        let before = result.len();
        match row.dataset.as_str() {
            "terrain" => {
                for &(provider, resolution_m, fallback) in &obs.terrain {
                    result.push(LayerAvailability {
                        provider: provider.into(),
                        resolution_m,
                        fallback,
                        ..base.clone()
                    });
                }
            }
            "categorical_land_cover" => {
                for &(provider, res, year, fallback) in &obs.cover {
                    result.push(LayerAvailability {
                        provider: provider.into(),
                        resolution_m: Some(res),
                        vintage: Some(year),
                        fallback,
                        ..base.clone()
                    });
                }
            }
            "measured_surfaces" => {
                base.fallback = row.valid_probes < row.requested_probes;
                if row.valid_probes > 0 {
                    base.provider = "Measured LiDAR surface".into();
                }
            }
            "population" => {
                base.resolution_m = Some(100);
                base.vintage = Some(2020);
                base.routes = obs.routes.clone();
                for (index, (&code, (path, density))) in obs.countries.iter().enumerate() {
                    let mut detail = LayerAvailability {
                        country: Some(code),
                        sample_density: *density,
                        ..base.clone()
                    };
                    if index >= crate::offline_task::MAX_POPULATION_COUNTRIES {
                        detail.skipped = true;
                        detail.checked_at = None;
                        detail.provider = "Not checked · country limit".into();
                    } else if let Some(receipt) =
                        obs.downloads.iter().rev().find(|d| d.path == *path)
                    {
                        detail.provider = receipt.endpoint.clone();
                        detail.downloaded = true;
                        detail.fallback = receipt.fallback;
                    } else if density.is_some() {
                        detail.provider = "WorldPop · origin unknown".into();
                    }
                    result.push(detail);
                }
            }
            _ => continue,
        }
        if before == result.len() {
            result.push(base);
        }
    }
    result
}
