use super::*;
use crate::{
    coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy},
    engine::{
        ambient_noise::AmbientNoiseConfig,
        coverage_cache::CoverageCache,
        landcover::{LandCoverConfig, LandCoverManager},
        population::PopulationManager,
        propagation::PropagationSettings,
        site_finder::{self, latlon_to_hex_global},
        terrain::{ElevationSource, TerrainManager, haversine_distance_m},
    },
    graph::{
        models::{NodeType, ResolvedNodeProfile},
        routing::MeshNetwork,
    },
    jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake},
    repeater_path::{RepeaterCandidateMode, candidate_is_excluded, validate_candidate_inputs},
};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Resources {
    pub terrain: Arc<TerrainManager>,
    pub land_cover: Arc<LandCoverManager>,
    pub population: Arc<PopulationManager>,
    pub clutter: LandCoverConfig,
    pub propagation: PropagationSettings,
    pub cache: Arc<Mutex<CoverageCache>>,
}

impl Resources {
    pub fn from_engine(engine: &crate::headless::Engine) -> Self {
        Self {
            terrain: engine.terrain().clone(),
            land_cover: engine.land_cover().clone(),
            population: engine.population().clone(),
            clutter: engine.land_cover_config(),
            propagation: engine.propagation(),
            cache: Arc::new(Mutex::new(CoverageCache::new(engine.cache_root()))),
        }
    }
}

fn coordinate(lat: f64, lon: f64) -> bool {
    (-85.0..=85.).contains(&lat) && (-180.0..=180.).contains(&lon)
}
fn valid_tiers(tiers: &[Tier]) -> bool {
    tiers.len() <= 8
        && tiers.iter().all(|t| {
            (0.1..=1000.).contains(&t.height_m)
                && (0.001..=1e9).contains(&t.cost)
                && t.azimuth_deg.is_none_or(|a| (0.0..=360.).contains(&a))
        })
}

impl Request {
    fn validate(&self, mesh: &MeshNetwork) -> Result<(), String> {
        if !(2000..=15000).contains(&self.demand_count)
            || !(100..=500).contains(&self.candidate_count)
            || self.inventory.len() + self.inventory_nodes.len() > 500
            || self.facilities.len() > 256
            || self.excluded_classes.len() > 256
            || !(100.0..=200_000.).contains(&self.range_m)
            || !(100.0..=300_000.).contains(&self.max_link_m)
            || !(-100.0..=100.).contains(&self.minimum_margin_db)
            || !(-100.0..=100.).contains(&self.link_margin_db)
            || self.configurations.is_empty()
            || !valid_tiers(&self.configurations)
            || self
                .system_id
                .as_deref()
                .is_some_and(|id| mesh.get_system(id).is_none())
            || self.facilities.iter().any(|f| {
                !coordinate(f.lat, f.lon)
                    || !(0.001..=1e10).contains(&f.weight)
                    || f.baseline_db.is_some_and(|m| !(-500.0..=500.).contains(&m))
            })
        {
            return Err(
                "Invalid demand, inventory, radio configuration, range or facility settings."
                    .into(),
            );
        }
        validate_candidate_inputs(&RepeaterCandidateMode::Corridor, &self.exclusions)
    }
    fn demand(
        &self,
        resources: &Resources,
        mesh: &MeshNetwork,
        cancel: &CancellationToken,
    ) -> Result<(Vec<Demand>, f64), String> {
        let mut vertices = self.polygon.clone();
        if vertices.is_empty() {
            let mut west = 180_f64;
            let mut east = -180_f64;
            let mut south = 90_f64;
            let mut north = -90_f64;
            for n in mesh.nodes() {
                check(cancel)?;
                west = west.min(n.lon);
                east = east.max(n.lon);
                south = south.min(n.lat);
                north = north.max(n.lat);
            }
            if west > east {
                return Err("Supply an area or place a backbone first.".into());
            }
            let pad = (self.range_m / 222640.).clamp(0.008, 0.1);
            vertices = vec![
                (south - pad, west - pad),
                (north + pad, west - pad),
                (north + pad, east + pad),
                (south - pad, east + pad),
            ];
        }
        let polygon = [RepeaterExclusionPolygon {
            id: "target".into(),
            vertices,
        }];
        validate_candidate_inputs(&RepeaterCandidateMode::Corridor, &polygon)?;
        let (w, s, e, n) = polygon[0].vertices.iter().fold(
            (180_f64, 90_f64, -180_f64, -90_f64),
            |(w, s, e, n), &(y, x)| (w.min(x), s.min(y), e.max(x), n.max(y)),
        );
        let width = (e - w) * site_finder::GRID_LON_M_PER_DEG;
        let height = (n - s) * site_finder::GRID_LAT_M_PER_DEG;
        let target = self.demand_count - self.facilities.len();
        let mut resolution = (width * height / (2.598 * target as f64)).sqrt();
        let mut positions = vec![];
        for _ in 0..6 {
            check(cancel)?;
            if !(10.0..=5000.).contains(&resolution)
                || width.max(height) / resolution > 5000.
                || width * height / resolution.powi(2) > 180_000.
            {
                break;
            }
            positions.clear();
            for (y, x) in site_finder::scan_points_for_bounds((w, s, e, n), resolution) {
                check(cancel)?;
                if candidate_is_excluded(y, x, &polygon) {
                    positions.push((y, x));
                }
            }
            if positions.len() >= target {
                break;
            }
            resolution *= ((positions.len() as f64 / target as f64).sqrt() * 0.98).max(0.5);
        }
        if positions.len() < target {
            return Err(
                "Choose a compact target with a 10–5000 m grid and enough demand samples.".into(),
            );
        }
        let mut demand = Vec::with_capacity(self.demand_count);
        for j in 0..target {
            check(cancel)?;
            let (lat, lon) = positions[j * positions.len() / target];
            let area_km2 = 2.598076211 * resolution.powi(2) * site_finder::hex_ground_x_scale(lat)
                / 1e6
                * positions.len() as f64
                / target as f64;
            let people = if self.population {
                let density = resources
                    .population
                    .population_density_at_point(lat, lon)
                    .filter(|p| p.is_finite() && *p >= 0.)
                    .ok_or("WorldPop is unavailable at a demand point.")?;
                area_km2 * density
            } else {
                0.
            };
            demand.push(Demand {
                position: (lat, lon),
                area_km2,
                people,
                weight: if self.population { people } else { area_km2 },
                baseline_db: None,
            });
        }
        for f in &self.facilities {
            demand.push(Demand {
                position: (f.lat, f.lon),
                weight: f.weight,
                people: 0.,
                area_km2: 0.,
                baseline_db: f.baseline_db,
            });
        }
        Ok((demand, resolution))
    }

    fn inventory(
        &self,
        mesh: &MeshNetwork,
        res: &Resources,
        demand: &[Demand],
        resolution: f64,
        cancel: &CancellationToken,
    ) -> Result<Vec<Inventory>, String> {
        let mut inventory = self.inventory.clone();
        for &id in &self.inventory_nodes {
            let node = mesh.get_node(id).ok_or("Unknown inventory node.")?;
            inventory.push(Inventory {
                id: format!("node-{id}"),
                lat: node.lat,
                lon: node.lon,
                configurations: vec![],
            });
        }
        let auto = inventory.is_empty();
        let mut ids = HashSet::new();
        let mut coords = HashSet::new();
        for site in &inventory {
            if !coordinate(site.lat, site.lon)
                || site.id.trim().is_empty()
                || site.id.len() > 128
                || !ids.insert(site.id.clone())
                || !valid_tiers(&site.configurations)
                || !coords.insert((
                    (site.lat * 1e7).round() as i64,
                    (site.lon * 1e7).round() as i64,
                ))
            {
                return Err(
                    "Candidate locations and IDs must be distinct, with valid heights and costs."
                        .into(),
                );
            }
        }
        let mut sampler = res.terrain.cached_worker_sampler();
        if auto {
            // Use the Site Finder footprint probes to nominate the highest
            // observed point of each scan hex before spatial suppression.
            for (i, d) in demand.iter().enumerate().filter(|(_, d)| d.area_km2 > 0.) {
                check(cancel)?;
                let mut peak = None;
                for (lat, lon) in
                    site_finder::site_origin_probe_points(d.position, resolution, d.position.0)
                {
                    let sample = sampler.sample(lat, lon);
                    if sample.source != ElevationSource::Fallback
                        && peak.is_none_or(|(z, _, _)| z < sample.elevation_m)
                    {
                        peak = Some((sample.elevation_m, lat, lon));
                    }
                }
                if let Some((_, lat, lon)) = peak {
                    inventory.push(Inventory {
                        id: format!("peak-{i}"),
                        lat,
                        lon,
                        configurations: vec![],
                    });
                }
            }
        }
        let mut ranked = vec![];
        for item in inventory {
            check(cancel)?;
            let (lat, lon) = (item.lat, item.lon);
            if candidate_is_excluded(lat, lon, &self.exclusions) {
                continue;
            }
            let sample = sampler.sample(lat, lon);
            if sample.source == ElevationSource::Fallback || !sample.elevation_m.is_finite() {
                continue;
            }
            let class = res
                .land_cover
                .load_cached_tile_for_point_arc(lat, lon)
                .map(|t| t.get_pixel(lat, lon));
            if site_finder::is_water_sample(class, sample.elevation_m)
                || self.excluded_classes.contains(&class.unwrap_or(0))
            {
                continue;
            }
            ranked.push((sample.elevation_m, item));
        }
        if auto {
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        }
        let mut sites = Vec::<Inventory>::new();
        for (_, item) in ranked {
            check(cancel)?;
            if auto
                && sites.iter().any(|p| {
                    haversine_distance_m(p.lat, p.lon, item.lat, item.lon) < 2. * resolution
                })
            {
                continue;
            }
            sites.push(item);
            if auto && sites.len() == self.candidate_count {
                break;
            }
        }
        if sites.is_empty() {
            return Err(
                "No suitable candidates. Check cached terrain, water and exclusion settings."
                    .into(),
            );
        }
        Ok(sites)
    }
}

struct Builder<'a> {
    r: &'a Request,
    resources: &'a Resources,
    cancel: &'a CancellationToken,
    frequency: f64,
    noise: &'a AmbientNoiseConfig,
}

impl Builder<'_> {
    /// The same CPU radial sweep as an ordinary full (non-preview)
    /// coverage run. Keep per-radio margins before taking any maxima.
    fn coverage(
        &self,
        nodes: &[ResolvedNodeProfile],
        demand: &[Demand],
        resolution: f64,
    ) -> Result<Vec<Row>, String> {
        let mut keys = HashMap::new();
        for (j, d) in demand.iter().enumerate() {
            keys.entry(latlon_to_hex_global(d.position.0, d.position.1, resolution))
                .or_insert_with(Vec::new)
                .push(j);
        }
        let scale = self.r.range_m / resolution;
        if scale > 190. {
            return Err("Coverage range is too large for the demand grid. Reduce the range or enlarge the target polygon.".into());
        }
        let mut rows = vec![Row::empty(demand.len()); nodes.len()];
        let batch = (50000. / (scale * scale * 2.)).clamp(1., 32.) as usize;
        for group in nodes.chunks(batch) {
            check(self.cancel)?;
            // Best Unit keeps the individual margins needed to score any
            // subset later. Refuse grid coarsening instead of assigning
            // a returned cell to the wrong demand index.
            let flag = Arc::new(AtomicU64::new(1));
            let min = self.r.minimum_margin_db;
            let res = self.resources;
            let run = CoverageRun {
                shared_surface_context: Default::default(),
                nodes: group.to_vec(),
                is_preview: false,
                target_nodes: None,
                policy: CoverageRunPolicy::Normal,
                test_node: crate::headless::link::default_receiver(),
                mode: CoverageMode::TxCoverage,
                merge_mode: CoverageMergeMode::BestUnit,
                algorithm: CoverageAlgorithm::RadialSweep,
                frequency_mhz: self.frequency,
                snr_threshold: min,
                best_unit_threshold: min,
                snr_good: min + 20.,
                snr_fair: min + 10.,
                snr_marginal: min,
                smooth_coverage_colors: false,
                hex_resolution_m: resolution,
                range_m: self.r.range_m,
                angular_resolution_deg: 1.,
                visible_bounds: None,
                best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                land_cover_config: res.clutter.clone(),
                propagation: res.propagation.clone(),
                ambient_noise: self.noise.clone(),
                terrain: res.terrain.clone(),
                land_cover: res.land_cover.clone(),
                cache: res.cache.clone(),
                gpu: None,
                use_gpu_acceleration: false,
                lidar_storage: Default::default(),
                cancel_flag: flag.clone(),
                version: 1,
                is_height_study: false,
                study_budget: None,
                on_budget_exceeded: None,
                on_missing_terrain: None,
            };
            let (tx, rx) = mpsc::sync_channel(2);
            let worker = std::thread::Builder::new()
                .name("portfolio-coverage".into())
                .spawn(move || run.run(tx, Wake::noop()))
                .map_err(|e| e.to_string())?;
            let mut finished = false;
            let mut bad_grid = false;
            loop {
                if self.cancel.is_canceled() {
                    flag.store(2, Ordering::Release);
                }
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(update) => {
                        finished |= update.is_finished;
                        bad_grid |= update
                            .grid_resolution_m
                            .is_some_and(|r| (r - resolution).abs() > 1e-6);
                        for cell in update.hexes {
                            if cell.unavailable_offline {
                                continue;
                            }
                            let (y, x) = cell.center();
                            let Some(indices) = keys.get(&latlon_to_hex_global(y, x, resolution))
                            else {
                                continue;
                            };
                            if let Some(best) = cell.best_unit {
                                for m in best.margins {
                                    if let Some(site) = best.nodes.get(m.node_index as usize) {
                                        for &j in indices {
                                            rows[site.id as usize].record(
                                                j,
                                                m.fade_margin_db as f64,
                                                min,
                                            );
                                        }
                                    }
                                }
                            } else if group.len() == 1 {
                                for &j in indices {
                                    rows[group[0].id as usize].record(j, cell.snr_db, min);
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            worker
                .join()
                .map_err(|_| "Portfolio coverage worker failed.")?;
            check(self.cancel)?;
            if !finished || bad_grid {
                return Err("Full CPU coverage could not finish at the requested grid size. Check cached terrain and range.".into());
            }
        }
        Ok(rows)
    }

    fn backbone(
        &self,
        sites: &[Candidate],
        nodes: &[ResolvedNodeProfile],
    ) -> Result<Vec<Link>, String> {
        let res = self.resources;
        let mut gate = crate::link_solve::ProtoLinkGate::new(
            &res.terrain,
            &res.land_cover,
            &res.clutter,
            &res.propagation,
            self.frequency,
            self.r.link_margin_db,
            self.cancel.flag(),
        );
        let mut pairs = vec![];
        for (i, a) in nodes.iter().enumerate() {
            check(self.cancel)?;
            for (j, b) in nodes.iter().enumerate().skip(i + 1) {
                // A user ID may also be the display label of an existing
                // anchor. Only tiers of a proposed site are alternatives.
                if (sites[i].cost > 0. && sites[i].id == sites[j].id)
                    || !crate::engine::link_budget::node_types_can_link(a, b)
                {
                    continue;
                }
                let Some(freq) = a.radio.pair_mhz(b.radio, self.frequency) else {
                    continue;
                };
                let d = haversine_distance_m(a.lat, a.lon, b.lat, b.lon);
                if (1.0..=self.r.max_link_m).contains(&d)
                    && (freq != self.frequency || gate.keeps_pair(a, b, d))
                {
                    pairs.push((i, j, freq));
                }
            }
        }
        let links = pairs
            .par_iter()
            .filter_map(|&(a, b, freq)| {
                let canceled = || self.cancel.is_canceled();
                if canceled() {
                    return None;
                }
                crate::engine::download_tracker::with_cached_downloads_only(|| {
                    let evaluation =
                        crate::link_eval::evaluate_link_profile_with_settings_cancellable(
                            &nodes[a],
                            &nodes[b],
                            freq,
                            &res.terrain,
                            &res.land_cover,
                            &res.clutter,
                            &res.propagation,
                            &canceled,
                        )?;
                    if evaluation.fallback_samples > 0 || !evaluation.path_loss_db.is_finite() {
                        return None;
                    }
                    use crate::engine::path_budget::{
                        BudgetContext, ReferenceLevel, build_directional_budgets,
                    };
                    let [f, r] = build_directional_budgets(
                        &evaluation,
                        &[nodes[a].clone(), nodes[b].clone()],
                        BudgetContext {
                            land_cover: &res.land_cover,
                            population: Some(&res.population),
                            ambient_noise: self.noise,
                            reference: ReferenceLevel::NoiseFloor,
                            canceled: &canceled,
                        },
                    );
                    let forward_db = f.ok()?.budget.fade_margin_db;
                    let reverse_db = r.ok()?.budget.fade_margin_db;
                    (forward_db.is_finite()
                        && reverse_db.is_finite()
                        && forward_db.min(reverse_db) >= self.r.link_margin_db)
                        .then_some(Link {
                            a,
                            b,
                            forward_db,
                            reverse_db,
                        })
                })
            })
            .collect();
        check(self.cancel)?;
        Ok(links)
    }
}

pub fn prepare(
    mesh: &MeshNetwork,
    resources: &Resources,
    r: &Request,
    cancel: &CancellationToken,
) -> Result<Prepared, String> {
    let start = Instant::now();
    check(cancel)?;
    r.validate(mesh)?;
    let (demand, resolution_m) = r.demand(resources, mesh, cancel)?;
    let inventory = r.inventory(mesh, resources, &demand, resolution_m, cancel)?;
    let mut sites = vec![];
    let mut nodes = vec![];
    for n in mesh.nodes() {
        check(cancel)?;
        if !n.enabled || n.node_type == NodeType::Marker || r.inventory_nodes.contains(&n.id) {
            continue;
        }
        if sites.len() >= 128 {
            return Err("At most 128 existing active radios are supported.".into());
        }
        let radio = mesh.resolve_node(n.id).ok_or("Missing existing radio.")?;
        sites.push(Candidate {
            id: format!("existing-{}", n.id),
            config: 0,
            cost: 0.,
            node: n.clone(),
        });
        nodes.push(radio);
    }
    if sites.is_empty() {
        return Err("Add at least one existing backbone radio.".into());
    }
    let roots = sites.len();
    let system = r.system_id.as_deref().and_then(|id| mesh.get_system(id));
    for item in inventory {
        let tiers = if item.configurations.is_empty() {
            &r.configurations
        } else {
            &item.configurations
        };
        for (config, tier) in tiers.iter().enumerate() {
            if sites.len() - roots >= 1000 {
                return Err("Limit the inventory to 1000 configurations.".into());
            }
            let node = NodeProfile {
                lat: item.lat,
                lon: item.lon,
                name: item.id.clone(),
                system_id: r.system_id.clone(),
                antenna_height_agl: Some(tier.height_m),
                antenna_azimuth_deg: tier.azimuth_deg,
                antenna_directional: tier.azimuth_deg.map(|_| true),
                coverage_resolution_m: resolution_m,
                coverage_range_m: Some(r.range_m),
                ..Default::default()
            };
            nodes.push(node.resolve(system));
            sites.push(Candidate {
                id: item.id.clone(),
                config,
                cost: tier.cost,
                node,
            });
        }
    }
    for (i, node) in nodes.iter_mut().enumerate() {
        node.id = i as u32;
        node.coverage_resolution_m = resolution_m;
        node.coverage_range_m = Some(r.range_m);
        crate::engine::site_assumptions::validate_radio_profile("Portfolio", node)?;
    }
    let builder = Builder {
        r,
        resources,
        cancel,
        frequency: mesh.frequency_mhz,
        noise: &mesh.config.ambient_noise,
    };
    let links = builder.backbone(&sites, &nodes)?;
    let mut adj = vec![vec![]; sites.len()];
    for link in &links {
        adj[link.a].push(link.b);
        adj[link.b].push(link.a);
    }
    for row in &mut adj {
        row.sort_unstable();
    }
    let rows = builder.coverage(&nodes, &demand, resolution_m)?;
    let mut baseline = vec![0; demand.len().div_ceil(64)];
    if r.subtract_existing {
        for row in &rows[..roots] {
            solver::add(&mut baseline, &row.covered);
        }
    }
    for (i, d) in demand.iter().enumerate() {
        if d.baseline_db.is_some_and(|m| m >= r.minimum_margin_db) {
            baseline[i / 64] |= 1 << (i % 64);
        }
    }
    Ok(Prepared {
        demand,
        sites,
        roots,
        links,
        adj,
        rows,
        baseline,
        resolution_m,
        preparation_ms: start.elapsed().as_secs_f64() * 1000.,
    })
}
