//! Read-only all-pairs worker. The link graph, saved viability results and
//! route/recipient lists never determine which sources reach this receiver.
use super::{
    RadioId, RadioSnapshot, SimError,
    profiles::{RADIO, RadioProfile},
};
use crate::{
    analysis::jobs::CancellationToken,
    engine::{
        landcover::LandCoverConfig,
        path_budget::{ReferenceLevel, budget},
        propagation::{PredictionProvenance, PropagationSettings, enter_settings_snapshot},
        terrain::{haversine_distance_m, is_main_thread},
    },
    graph::models::ResolvedNodeProfile,
    link_eval::evaluate_link_profile_for_calibration,
    link_solve::LinkSolve,
};
use std::{collections::BTreeMap, sync::Arc};

/// Received power at the antenna system output, before demodulator rejection.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PowerEvidence {
    Known(f64),
    Bounded { lower_dbm: f64, upper_dbm: f64 },
    Unknown,
}

impl PowerEvidence {
    pub(super) fn bounds(self) -> Option<(f64, f64)> {
        match self {
            Self::Known(dbm) => Some((dbm, dbm)),
            Self::Bounded {
                lower_dbm,
                upper_dbm,
            } => Some((lower_dbm, upper_dbm)),
            Self::Unknown => None,
        }
    }
}

/// Synthetic, constant received power for one directed path. A missing entry
/// conveys neither zero power nor a known propagation delay.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferencePath {
    tx: RadioId,
    rx: RadioId,
    range_m: f64,
    power: PowerEvidence,
}
impl ReferencePath {
    pub fn new(tx: RadioId, rx: RadioId, range_m: f64, power: PowerEvidence) -> Self {
        Self {
            tx,
            rx,
            range_m,
            power,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Reference(&'a [ReferencePath]),
    Terrain(&'a LinkSolve),
    Prepared(&'a Arc<Medium>),
}

impl<'a> RadioSnapshot<'a> {
    pub fn with_reference_paths(mut self, paths: &'a [ReferencePath]) -> Self {
        self.source = Source::Reference(paths);
        self
    }

    /// Bind the complete network, before neighbor filtering. Network IDs must
    /// match scenario IDs. Explicit project carriers take precedence over the
    /// project's center frequency. V1 modem timing and transmit power come
    /// from the prepared simulation, never from noise-adjusted link fields.
    pub fn with_link_solve(mut self, solve: &'a LinkSolve) -> Self {
        self.source = Source::Terrain(solve);
        self
    }

    /// Replay the captured RF environment independently of later project edits.
    /// The caller owns the association with that project revision. We additionally
    /// check identities and effective powers against the prepared scenario.
    pub fn with_prepared_medium(mut self, medium: &'a Arc<Medium>) -> Self {
        self.source = Source::Prepared(medium);
        self
    }

    pub(super) fn uses_terrain(&self) -> bool {
        match self.source {
            Source::Terrain(_) => true,
            Source::Reference(_) => false,
            Source::Prepared(medium) => medium.settings.is_some(),
        }
    }
}

#[derive(Debug)]
pub struct Medium {
    pub(super) profiles: BTreeMap<RadioId, RadioProfile>,
    // Same canonical ID order as profiles, even for stations with missing paths.
    tx_powers: Box<[f64]>,
    paths: BTreeMap<(RadioId, RadioId), Path>,
    settings: Option<TerrainSettings>,
}

#[derive(Debug, serde::Serialize)]
pub struct TerrainSettings {
    pub propagation: PropagationSettings,
    pub land_cover: LandCoverConfig,
    pub terrain_revision: u64,
    pub land_cover_revision: usize,
    pub terrain_configuration: u64,
    pub worldcover_configuration: u64,
    pub scene_deletion_revision: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct Path {
    pub power: PowerEvidence,
    pub range_m: f64,
    pub terrain: Option<TerrainEvidence>,
    pub omission: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct TerrainEvidence {
    pub sources: String,
    pub surface_use: crate::engine::itm_dsm::SurfaceUse,
    pub samples: usize,
    pub prediction: PredictionProvenance,
    pub frequency_hz: u32,
    pub tx_power_dbm: f64,
    pub eirp_dbm: f64,
    pub calibration_db: f64,
    pub loss_db: f64,
    pub receiver_gain_dbi: f64,
    pub receiver_loss_db: f64,
}

impl Medium {
    pub fn missing_path_count(&self) -> usize {
        let n = self.profiles.len();
        n * n.saturating_sub(1)
            - self
                .paths
                .values()
                .filter(|p| p.power != PowerEvidence::Unknown)
                .count()
    }

    pub fn settings(&self) -> Option<&TerrainSettings> {
        self.settings.as_ref()
    }

    pub fn path(&self, tx: RadioId, rx: RadioId) -> Option<&Path> {
        self.paths.get(&(tx, rx))
    }

    pub fn received(&self, tx: RadioId, rx: RadioId) -> PowerEvidence {
        self.path(tx, rx)
            .map_or(PowerEvidence::Unknown, |p| p.power)
    }
}

/// Prepare a reusable RF snapshot on a worker. Apply the run's limits before
/// terrain work, then charge the same storage against every run that uses it.
pub fn prepare_run_medium(
    input: &RadioSnapshot<'_>,
    cancel: &CancellationToken,
    limits: super::scenario::Limits,
) -> Result<Arc<Medium>, SimError> {
    build_run_medium(input, cancel, &mut super::limits::Budget::new(limits))
}

/// Charge the run-owned maps and retained evidence before doing any RF work.
/// Existing terrain caches and link solver scratch belong to the S4 worker.
pub(super) fn build_run_medium(
    input: &RadioSnapshot<'_>,
    cancel: &CancellationToken,
    budget: &mut super::limits::Budget,
) -> Result<Arc<Medium>, SimError> {
    cancel.check().map_err(|_| SimError::Canceled)?;
    let n = input.endpoints().len();
    let pairs = n * (n - 1);
    let count = match input.source {
        Source::Reference(paths) if paths.len() > pairs => {
            return Err(SimError::InvalidInput("Too many directional paths"));
        }
        Source::Reference(paths) => paths.len(),
        Source::Terrain(_) => pairs,
        Source::Prepared(medium) => {
            if medium.profiles.len() != n
                || input
                    .endpoints()
                    .iter()
                    .zip(medium.profiles.keys().zip(&medium.tx_powers))
                    .any(|(e, (&id, &power))| {
                        e.id != id || e.radio.is_none_or(|r| r.effective_tx_dbm() != power)
                    })
            {
                return Err(SimError::InvalidInput(
                    "Captured paths require matching radios and transmit powers",
                ));
            }
            medium.paths.len()
        }
    };
    budget.work((n + count) as u64)?;
    // Conservative BTreeMap allowance including keys, child pointers and
    // partially filled nodes. Rust 1.95 holds up to 11 entries per node
    // and at least five per non-root node. Counts never exceed 4,032.
    fn map_bytes<K, V>(entries: usize) -> u64 {
        if entries == 0 {
            return 0;
        }
        let nodes = 1 + entries.div_ceil(5);
        (nodes * (128 + 16 * (size_of::<K>() + size_of::<V>() + size_of::<usize>()))) as u64
    }
    budget.reserve(
        size_of::<Medium>() as u64
            + (size_of::<[usize; 2]>() + n * size_of::<f64>()) as u64
            + map_bytes::<RadioId, RadioProfile>(n)
            + map_bytes::<(RadioId, RadioId), Path>(count),
    )?;
    let settings = match input.source {
        Source::Terrain(solve) => Some((&solve.propagation, &solve.land_cover_config)),
        Source::Prepared(medium) => medium.settings().map(|s| (&s.propagation, &s.land_cover)),
        Source::Reference(_) => None,
    };
    if let Some((propagation, cover)) = settings {
        // Inline path evidence is in Path. Each pair additionally retains
        // a summary of seven fixed source labels or a static omission, and
        // may clone the selected P.1812 revision. Charge settings once.
        let revision = propagation
            .p1812_complete
            .as_ref()
            .map_or(0, |p| p.revision.len() as u64);
        budget.reserve(
            (count as u64)
                .saturating_mul(1_024u64.saturating_add(revision))
                .saturating_add(revision),
        )?;
        for capacity in [
            cover.clutter_heights.capacity(),
            cover.clutter_densities.capacity(),
        ] {
            budget.reserve((capacity as u64).saturating_mul(64).saturating_add(128))?;
        }
        for source in &cover.worldcover_sources {
            cancel.check().map_err(|_| SimError::Canceled)?;
            budget.work(1)?;
            budget.reserve(size_of_val(source) as u64)?;
            for bytes in [
                source.name.len(),
                source.sha256.len(),
                source.original_path.as_os_str().len(),
                source.cached_path.as_os_str().len(),
                source.vertical_units.len(),
                source.vertical_datum.len(),
            ] {
                budget.reserve(bytes as u64)?;
            }
        }
    }
    match input.source {
        Source::Prepared(medium) => Ok(Arc::clone(medium)),
        _ => build_medium(input, cancel).map(Arc::new),
    }
}

/// Worker only. At most 64 × 63 ordered pairs, one surface profile at a time.
/// The immutable result can be shared across traffic runs.
pub fn build_medium(
    input: &RadioSnapshot<'_>,
    cancel: &CancellationToken,
) -> Result<Medium, SimError> {
    let check = || cancel.check().map_err(|_| SimError::Canceled);
    check()?;
    let mut medium = Medium {
        profiles: input.endpoints().iter().map(|e| (e.id, RADIO)).collect(),
        tx_powers: input
            .endpoints()
            .iter()
            .map(|e| {
                e.radio
                    .map(|r| r.effective_tx_dbm())
                    .ok_or(SimError::InvalidEndpoint(e.id, "Missing radio settings"))
            })
            .collect::<Result<_, _>>()?,
        paths: BTreeMap::new(),
        settings: None,
    };
    let n = input.endpoints().len();
    match input.source {
        Source::Prepared(_) => {
            return Err(SimError::InvalidInput(
                "Use prepare_run_medium to share an existing medium",
            ));
        }
        Source::Reference(paths) => {
            if paths.len() > n * (n - 1) {
                return Err(SimError::InvalidInput("Too many directional paths"));
            }
            for &ReferencePath {
                tx,
                rx,
                range_m,
                power,
            } in paths
            {
                check()?;
                if tx == rx
                    || input.endpoint(tx).is_none()
                    || input.endpoint(rx).is_none()
                    || !(0.0..=21_000_000.).contains(&range_m)
                    || power
                        .bounds()
                        .is_some_and(|(lo, hi)| !lo.is_finite() || !hi.is_finite() || lo > hi)
                    || medium.paths.contains_key(&(tx, rx))
                {
                    return Err(SimError::InvalidInput(
                        "Invalid or duplicate directional path",
                    ));
                }
                medium.paths.insert(
                    (tx, rx),
                    Path {
                        power,
                        range_m,
                        terrain: None,
                        omission: None,
                    },
                );
            }
        }
        Source::Terrain(solve) => {
            if is_main_thread() || solve.nodes.len() != n {
                return Err(SimError::InvalidInput(
                    "Expected a complete network on a worker",
                ));
            }
            let mut nodes = BTreeMap::new();
            for node in &solve.nodes {
                let id = u64::from(node.id);
                let radio = input
                    .endpoint(id)
                    .and_then(|e| e.radio)
                    .ok_or(SimError::InvalidEndpoint(id, "Missing scenario settings"))?;
                let hz = node.radio.hz(solve.frequency_mhz);
                if !(20_000_000..=u64::from(u32::MAX)).contains(&hz)
                    || node.radio.follow_peer
                    || !(-90.0..=90.0).contains(&node.lat)
                    || !(-180.0..=180.0).contains(&node.lon)
                    || nodes.contains_key(&id)
                {
                    return Err(SimError::InvalidEndpoint(
                        id,
                        "Expected unique fixed-frequency stations and valid coordinates",
                    ));
                }
                let mut site = node.clone();
                site.tx_power_dbm = radio.effective_tx_dbm();
                medium.profiles.insert(
                    id,
                    RadioProfile {
                        frequency_hz: hz as u32,
                        ..RADIO
                    },
                );
                nodes.insert(id, site);
            }
            let revision = || {
                (
                    solve.terrain.terrain_data_version(),
                    solve.land_cover.data_revision(),
                    solve.terrain.configuration_revision(),
                    solve.land_cover.worldcover_configuration_revision(),
                    solve.terrain.scene_deletion_revision(),
                )
            };
            let before = revision();
            let terrain = solve.terrain.fork_for_link_cache();
            let land_cover = solve
                .land_cover
                .fork_for_link_cache()
                .ok_or(SimError::Canceled)?;
            let _snapshot = enter_settings_snapshot(solve.propagation.clone());
            for (&rx, receiver) in &nodes {
                let mut probe = receiver.clone();
                for (&tx, source) in &nodes {
                    if tx == rx {
                        continue;
                    }
                    check()?;
                    // Reading a new tile can advance the data revisions. Let
                    // that pass warm all directions, then discard it below.
                    // Restarting on every tile can starve even a small study.
                    // Configuration edits and deleted scenes still stop now.
                    let current = revision();
                    if current.2 != before.2 || current.3 != before.3 || current.4 != before.4 {
                        return Err(SimError::Canceled);
                    }
                    let hz = medium.profiles[&tx].frequency_hz;
                    // Evaluate at the emitted carrier. A receiver tuned elsewhere
                    // still sees energy. Selectivity belongs to the medium.
                    probe.radio.frequency_hz = Some(u64::from(hz));
                    let result = evaluate_link_profile_for_calibration(
                        source,
                        &probe,
                        f64::from(hz) / 1e6,
                        &terrain,
                        &land_cover,
                        &solve.land_cover_config,
                        &solve.propagation,
                        cancel.flag(),
                    );
                    check()?;
                    let path = directional_path(source, receiver, hz, result);
                    medium.paths.insert((tx, rx), path);
                }
            }
            if revision() != before {
                return Err(SimError::Canceled);
            }
            medium.settings = Some(TerrainSettings {
                propagation: solve.propagation.clone(),
                land_cover: solve.land_cover_config.clone(),
                terrain_revision: before.0,
                land_cover_revision: before.1,
                terrain_configuration: before.2,
                worldcover_configuration: before.3,
                scene_deletion_revision: before.4,
            });
        }
    }
    check()?;
    Ok(medium)
}

fn directional_path(
    tx: &ResolvedNodeProfile,
    rx: &ResolvedNodeProfile,
    frequency_hz: u32,
    result: Result<crate::engine::parallel::LinkEvaluation, crate::link_eval::CalibrationGap>,
) -> Path {
    let range_m = haversine_distance_m(tx.lat, tx.lon, rx.lat, rx.lon);
    let missing = |reason| Path {
        range_m,
        power: PowerEvidence::Unknown,
        terrain: None,
        omission: Some(reason),
    };
    let eval = match result {
        Ok(value) => value,
        Err(gap) => return missing(gap.describe()),
    };
    let direction = budget(
        &eval,
        tx,
        rx,
        rx.rx_sensitivity_dbm,
        ReferenceLevel::Sensitivity,
        eval.path_loss_db,
        false,
    );
    if !direction.received_level_dbm.is_finite() {
        return missing("Nonfinite directional power".into());
    }
    Path {
        power: PowerEvidence::Known(direction.received_level_dbm),
        range_m,
        terrain: Some(TerrainEvidence {
            sources: eval.terrain_source_summary,
            surface_use: eval.surface_status.use_kind,
            samples: eval.terrain_profile.len(),
            prediction: eval.provenance,
            frequency_hz,
            tx_power_dbm: tx.tx_power_dbm,
            eirp_dbm: direction.eirp_toward_far_end_dbm,
            calibration_db: direction.calibration_db,
            loss_db: direction.path_loss_db,
            receiver_gain_dbi: direction.receive_gain_dbi,
            receiver_loss_db: rx.system_loss_db,
        }),
        omission: None,
    }
}
