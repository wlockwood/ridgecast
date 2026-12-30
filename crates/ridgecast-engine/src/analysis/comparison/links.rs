//! A solve stamp identifies the radio settings but not terrain or missing paths.
//! Re-evaluate the complete frozen graph once per connected study. Disk hits
//! can contain only positive links, so never infer a failure from a cache miss.
use super::*;
use crate::{
    engine::{
        landcover::{LandCoverConfig, LandCoverManager},
        link_cache::LinkCache,
        population::PopulationManager,
        propagation::PropagationSettings,
        terrain::TerrainManager,
    },
    graph::{
        link_results::{PairOutcome, PairRecord},
        models::ResolvedNodeProfile,
        routing::MeshNetwork,
    },
    jobs::CalcMessage,
    link_solve::LinkSolve,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

pub struct LinkResources<'a> {
    pub root: &'a Path,
    pub terrain: &'a Arc<TerrainManager>,
    pub land_cover: &'a Arc<LandCoverManager>,
    pub population: &'a Arc<PopulationManager>,
    pub propagation: &'a PropagationSettings,
    pub config: &'a LandCoverConfig,
}

/// Bracket the whole comparison, including coverage binding and facilities,
/// which can run on either side of the fresh link solve in the two adapters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ComparisonSources {
    live: [u64; 4],
    worldcover: u64,
    population: usize,
}

impl ComparisonSources {
    pub(in crate::analysis) fn ready(
        terrain: &TerrainManager,
        land: &Arc<LandCoverManager>,
        population: &PopulationManager,
    ) -> Option<Self> {
        Some(Self {
            live: [
                terrain.configuration_revision(),
                terrain.terrain_data_version(),
                land.ready_data_revision()? as u64,
                crate::engine::itm_dsm::data_revision(),
            ],
            worldcover: land.worldcover_configuration_revision(),
            population: population.data_revision(),
        })
    }

    pub fn capture(
        terrain: &TerrainManager,
        land: &LandCoverManager,
        population: &PopulationManager,
    ) -> Self {
        Self {
            live: super::super::evidence::live_data(terrain, land),
            worldcover: land.worldcover_configuration_revision(),
            population: population.data_revision(),
        }
    }
    pub fn check(self, current: Self) -> Result<(), AnalysisError> {
        if self != current || !self.live[0].is_multiple_of(2) || !self.worldcover.is_multiple_of(2)
        {
            return Err(Self::changed());
        }
        Ok(())
    }

    pub(crate) fn changed() -> AnalysisError {
        AnalysisError::MissingData("Study sources changed during comparison. Wait for data updates to finish, refresh coverage and any required links, then retry.".into())
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct LinkReceipt {
    pub data_digest: [u8; 32],
    pub retention_cutoff_db: f64,
    pub checked_directions: usize,
}

pub struct ComparisonLinks {
    snapshot: NetworkSnapshot,
    saved: Option<String>,
    expected: String,
    receipt: Option<LinkReceipt>,
    policy: ServicePolicy,
}

fn repair(reason: impl std::fmt::Display) -> AnalysisError {
    AnalysisError::MissingData(format!(
        "{reason}. Check terrain and land cover, then Solve links for all radios again and refresh coverage."
    ))
}

pub fn check_threshold(cutoff: f64, minimum: i16) -> Result<(), AnalysisError> {
    let margin = f64::from(minimum) / 10.;
    if !cutoff.is_finite() || margin < cutoff {
        return Err(AnalysisError::InvalidInput(format!(
            "Study margin {margin:.1} dB is below the link cutoff {cutoff} dB. Raise the study margin or lower the cutoff and solve all links again."
        )));
    }
    Ok(())
}

type Pair = (NodeId, NodeId);
struct Directions {
    fresh: Option<Vec<crate::graph::models::DirectedLink>>,
    required: HashSet<Pair>,
    passing: HashMap<Pair, (f32, f32)>,
    receivers: HashSet<NodeId>,
    minimum: i16,
}

impl Directions {
    fn new(
        nodes: &[ResolvedNodeProfile],
        frequency: f64,
        minimum: i16,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let mut required = HashSet::new();
        let mut receivers = HashSet::new();
        for a in nodes {
            cancel.check()?;
            for b in nodes {
                if a.id != b.id
                    && crate::engine::link_budget::node_types_can_link(a, b)
                    && a.radio.pair_mhz(b.radio, frequency).is_some()
                {
                    required.insert((a.id, b.id));
                    receivers.insert(b.id);
                }
            }
        }
        Ok(Self {
            fresh: None,
            required,
            passing: HashMap::new(),
            receivers,
            minimum,
        })
    }

    fn accept(&mut self, record: PairRecord) -> Result<(), AnalysisError> {
        let pair = (record.source, record.target);
        if !self.required.remove(&pair) {
            return Err(repair("Duplicate or unexpected direction"));
        }
        match record.outcome {
            PairOutcome::Passing { link } => {
                // A double just below the floor can narrow to equality in
                // the snapshot. Never credit a link the solver would drop.
                if (link.snr_db >= f64::from(self.minimum) / 10.)
                    != (link.snr_db as f32 >= f32::from(self.minimum) / 10.)
                {
                    return Err(AnalysisError::InvalidInput(format!(
                        "Link #{} to #{} is too close to the margin to classify at snapshot precision. Choose a different study margin.",
                        pair.0, pair.1
                    )));
                }
                self.passing
                    .insert(pair, (link.snr_db as f32, link.rsl_dbm as f32));
                if let Some(links) = &mut self.fresh {
                    links.push(link);
                }
            }
            PairOutcome::Unavailable { .. } => return Err(unavailable(pair)),
            PairOutcome::Pruned { .. } | PairOutcome::BelowMargin { .. } => {}
        }
        Ok(())
    }

    fn verify(
        &self,
        snapshot: &NetworkSnapshot,
        cancel: &CancellationToken,
    ) -> Result<(), AnalysisError> {
        if let Some(id) = self.receivers.iter().min() {
            return Err(AnalysisError::MissingData(format!(
                "Incomplete receiver noise for radio #{id}. Check atmospheric noise settings and frequency or supply a compatible measured floor, then solve links and coverage again."
            )));
        }
        if let Some(&pair) = self.required.iter().next() {
            return Err(unavailable(pair));
        }
        if self.passing.len() != snapshot.edges.len() {
            return Err(repair(
                "The current graph differs from the fresh full solve",
            ));
        }
        for edge in snapshot.edges.iter() {
            cancel.check()?;
            let pair = (
                snapshot.node_project_ids[usize::from(edge.from)],
                snapshot.node_project_ids[usize::from(edge.to)],
            );
            if self.passing.get(&pair) != Some(&(edge.rx_margin_db, edge.rx_power_dbm)) {
                return Err(repair(format!("Link #{} to #{} changed", pair.0, pair.1)));
            }
        }
        Ok(())
    }
}

fn unavailable((a, b): Pair) -> AnalysisError {
    repair(format!("No complete link evidence from #{a} to #{b}"))
}

/// Keep cancellation of the analysis distinct from an internal solver stop.
/// Drain as the solver runs so large batches do not accumulate in the caller.
fn verify_solve(
    solve: LinkSolve,
    directions: &mut Directions,
    cancel: &CancellationToken,
) -> Result<String, AnalysisError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let solve = solve.with_cancel(stop.clone());
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .spawn_scoped(scope, move || solve.verify_pairs(tx))
            .map_err(|err| AnalysisError::ComputationFailed(err.to_string()))?;
        let result = (|| {
            let mut expected = None;
            loop {
                cancel.check()?;
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(CalcMessage::NoiseResults(noise, _)) => {
                        directions.receivers.retain(|id| {
                            noise
                                .get(id)
                                .and_then(|result| result.complete_noise_floor_dbm())
                                .is_none()
                        });
                    }
                    Ok(CalcMessage::LinkCacheRecords(records)) => {
                        for record in records {
                            directions.accept(record)?;
                        }
                    }
                    Ok(CalcMessage::LinkInputs(key)) => expected = Some(key),
                    Ok(CalcMessage::Finished) => {
                        return expected.ok_or_else(|| repair("No link input identity"));
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(repair("Incomplete link solve"));
                    }
                    _ => {}
                }
            }
        })();
        stop.store(true, Ordering::Release);
        worker.join().map_err(|_| repair("Link worker stopped"))?;
        cancel.check()?;
        result
    })
}

impl ComparisonLinks {
    pub(in crate::analysis) fn check_propagation(
        propagation: &PropagationSettings,
    ) -> Result<(), AnalysisError> {
        if propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation.itm_dsm.coarse_global_obstruction
        {
            return Err(repair(
                "Cannot verify coarse global obstructions. Disable that layer for a connected study",
            ));
        }
        Ok(())
    }

    /// Finalists need a newly built graph, even when a saved graph exists.
    pub(in crate::analysis) fn fresh(
        mesh: &MeshNetwork,
        policy: ServicePolicy,
        resources: LinkResources<'_>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        Self::solve(mesh, None, policy, resources, cancel)
    }

    pub(in crate::analysis) fn graph(&self) -> &NetworkSnapshot {
        &self.snapshot
    }

    pub fn sample(
        mesh: &MeshNetwork,
        snapshot: &NetworkSnapshot,
        policy: ServicePolicy,
        resources: LinkResources<'_>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        Self::solve(mesh, Some(snapshot), policy, resources, cancel)
    }

    fn solve(
        mesh: &MeshNetwork,
        snapshot: Option<&NetworkSnapshot>,
        policy: ServicePolicy,
        resources: LinkResources<'_>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        let build = |mesh: &MeshNetwork| {
            super::super::builder::build_snapshot_cancellable(mesh, &Default::default(), cancel)
                .map(|(snapshot, _)| snapshot)
        };
        if policy.objective == ServiceObjective::Local {
            return Ok(Self {
                snapshot: match snapshot {
                    Some(graph) => graph.clone(),
                    None => build(mesh)?,
                },
                saved: None,
                expected: String::new(),
                receipt: None,
                policy,
            });
        }
        let cutoff = mesh.config.snr_color_marginal;
        check_threshold(cutoff, policy.links.minimum_margin_db_tenths)?;
        let stamp = mesh
            .links_inputs
            .as_deref()
            .filter(|s| !s.is_empty() && snapshot.is_some());
        if snapshot.is_some() && stamp.is_none() {
            return Err(repair("A current graph is required"));
        }
        let mut nodes = Vec::new();
        for profile in mesh.nodes().filter(|n| {
            n.enabled && (snapshot.is_some() || super::super::readiness::participant(n))
        }) {
            cancel.check()?;
            if nodes.len() >= 512 {
                return Err(AnalysisError::InvalidInput(
                    "A fresh all-pairs check supports up to 512 enabled nodes.".into(),
                ));
            }
            nodes.push(
                mesh.resolve_node(profile.id)
                    .ok_or_else(|| repair(format!("Cannot resolve radio {}", profile.id)))?,
            );
        }
        let mut directions = Directions::new(
            &nodes,
            mesh.frequency_mhz,
            policy.links.minimum_margin_db_tenths,
            cancel,
        )?;
        let checked_directions = directions.required.len();
        if snapshot.is_none() {
            directions.fresh = Some(Vec::new());
        }
        // Legacy files may omit evidence. A fresh solve supplies all missing
        // directions. Explicit failures in the current solve require repair.
        if let Some(cache) = &mesh.network_link_cache
            && Some(cache.inputs.as_str()) == stamp
            && cache.cutoff_db == cutoff
        {
            let mut seen = HashSet::new();
            for record in cache.records().rev() {
                cancel.check()?;
                let pair = (record.source, record.target);
                if directions.required.contains(&pair)
                    && seen.insert(pair)
                    && matches!(record.outcome, PairOutcome::Unavailable { .. })
                {
                    return Err(unavailable(pair));
                }
            }
        }
        let LinkResources {
            root,
            terrain,
            land_cover,
            population,
            propagation,
            config,
        } = resources;
        Self::check_propagation(propagation)?;
        let cache = Arc::new(LinkCache::new(root));
        let fingerprint = || {
            let data = cache.source_fingerprint(terrain, land_cover, propagation, &nodes, || {
                !cancel.is_canceled()
            });
            cancel.check()?;
            data.ok_or_else(|| repair("Cannot verify terrain and surface sources"))
        };
        let revisions = super::super::evidence::live_data(terrain, land_cover);
        let data_digest = fingerprint()?;
        let population_data_revision = population.data_revision();
        let solve = LinkSolve {
            cache: Some(cache.clone()),
            nodes: nodes.clone(),
            target: None,
            frequency_mhz: mesh.frequency_mhz,
            snr_marginal_db: cutoff,
            ambient_noise: mesh.config.ambient_noise.clone(),
            land_cover_config: config.clone(),
            propagation: propagation.clone(),
            terrain: terrain.clone(),
            land_cover: land_cover.clone(),
            population: population.clone(),
            lidar_storage: Default::default(),
            population_data_revision,
            propagation_status: "Checking comparison links".into(),
            cancel: None,
            saved_links: None,
        };
        let expected = verify_solve(solve, &mut directions, cancel)?;
        if stamp.is_some_and(|saved| expected != saved)
            || data_digest != fingerprint()?
            || revisions != super::super::evidence::live_data(terrain, land_cover)
            || population.data_revision() != population_data_revision
        {
            return Err(repair("Link settings or sources changed"));
        }
        let snapshot = match snapshot {
            Some(graph) => graph.clone(),
            None => {
                let mut solved = mesh.analysis_source_snapshot();
                solved.clear_links();
                let mut links = directions.fresh.take().unwrap_or_default();
                links.sort_unstable_by_key(|link| (link.source_id, link.target_id));
                for link in links {
                    cancel.check()?;
                    solved.add_link(link);
                }
                build(&solved)?
            }
        };
        directions.verify(&snapshot, cancel)?;
        Ok(Self {
            snapshot,
            saved: Some(expected.clone()),
            expected,
            policy,
            receipt: Some(LinkReceipt {
                data_digest,
                retention_cutoff_db: cutoff,
                checked_directions,
            }),
        })
    }

    pub fn inputs<'a>(
        self,
        coverage: Option<CoverageEvidence<'a>>,
        need: Option<&CoverageNeed>,
        facilities: Option<FacilityIndex>,
    ) -> Result<ComparisonInputs<'a>, AnalysisError> {
        let (coverage, need) = coverage.zip(need).ok_or_else(|| {
            AnalysisError::MissingData(
                "Calculate current two-way coverage for all enabled radios together.".into(),
            )
        })?;
        Ok(ComparisonInputs {
            snapshot: self.snapshot,
            link_inputs: self.saved,
            expected_link_inputs: self.expected,
            link_receipt: self.receipt,
            policy: self.policy,
            proposals: Vec::new(),
            coverage,
            need: need.clone(),
            facilities,
        })
    }
}
