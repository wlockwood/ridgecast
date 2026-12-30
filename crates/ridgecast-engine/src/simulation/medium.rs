//! Constant-power reference medium. A slice ends before any change to
//! the receiver's active set. No decode, sensing or routing decisions here.
pub use super::propagation::{Medium, PowerEvidence, ReferencePath, build_medium};
use super::{RadioId, SimError, Tick, profiles::RadioProfile};
use crate::engine::interference::sum_power_dbm;
use std::ops::Range;

pub const REJECTION_VERSION: &str = "synthetic-lora-coupling-v1";

/// Synthetic power fractions, not measured selectivity. Centers are in Hz.
/// SF7/SF8 rejection is 10 dB in either direction, with half the power
/// admitted at half-band offset. No extrapolation to other channel plans.
pub fn coupling(tx: RadioProfile, rx: RadioProfile) -> Option<f64> {
    // The table applies only inside one of the S3 SX1276 bands.
    if !matches!(
        (tx.frequency_hz, rx.frequency_hz),
        (137_000_000..=175_000_000, 137_000_000..=175_000_000)
            | (410_000_000..=525_000_000, 410_000_000..=525_000_000)
            | (862_000_000..=1_020_000_000, 862_000_000..=1_020_000_000)
    ) {
        return None;
    }
    let offset = tx.frequency_hz.abs_diff(rx.frequency_hz);
    match (
        tx.bandwidth_hz,
        rx.bandwidth_hz,
        tx.spreading_factor,
        rx.spreading_factor,
        offset,
    ) {
        (125_000, 125_000, 7, 7, 0) | (125_000, 125_000, 8, 8, 0) => Some(1.),
        (125_000, 125_000, 7, 8, 0) | (125_000, 125_000, 8, 7, 0) => Some(0.1),
        (125_000, 125_000, 7, 7, 62_500) | (125_000, 125_000, 8, 8, 62_500) => Some(0.5),
        (125_000, 125_000, 7, 8, 62_500) | (125_000, 125_000, 8, 7, 62_500) => Some(0.05),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Background {
    /// The caller explicitly excludes all simulated transmitters.
    ResidualDbm(f64),
    /// Cannot subtract an unspecified mix from a dynamic active set.
    IncludesTransmitters,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emission {
    pub tx: RadioId,
    pub start: Tick,
    pub end: Tick,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub tx: RadioId,
    /// Half-open arrival interval, including the full original duration.
    pub arrival: Range<Tick>,
    pub profile: RadioProfile,
    pub power: PowerEvidence,
    pub coupling: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnergySlice {
    pub rejection_version: &'static str,
    pub rx: RadioId,
    pub interval: Range<Tick>,
    pub receiver: RadioProfile,
    pub residual_dbm: Option<f64>,
    pub signals: Vec<Signal>,
}

impl Medium {
    /// Round range / vacuum light speed once to nearest µs, ties upward.
    /// Shift both edges by that delay, preserving adjacency exactly.
    pub fn arrival(&self, rx: RadioId, emission: Emission) -> Result<Range<Tick>, SimError> {
        let path = self
            .path(emission.tx, rx)
            .ok_or(SimError::InvalidInput("Unknown path delay"))?;
        if emission.start >= emission.end || !path.range_m.is_finite() {
            return Err(SimError::InvalidInput("Invalid emission or range"));
        }
        let delay = (path.range_m / 299.792_458).round() as u64;
        Ok(emission.start.checked_add(delay)?..emission.end.checked_add(delay)?)
    }

    /// Provide each remote transmitter's current or next locally arriving
    /// frame. Repeat at the returned end tick, replacing completed frames.
    /// This keeps work bounded by the radio count, even on long runs.
    pub fn slice(
        &self,
        rx: RadioId,
        mut interval: Range<Tick>,
        emissions: &[Emission],
        background: Background,
    ) -> Result<EnergySlice, SimError> {
        let receiver = *self
            .profiles
            .get(&rx)
            .ok_or(SimError::InvalidEndpoint(rx, "Unknown receiver"))?;
        if interval.is_empty() || emissions.len() >= self.profiles.len() {
            return Err(SimError::InvalidInput(
                "Expected a positive interval and at most one emission per remote radio",
            ));
        }
        let residual_dbm = match background {
            Background::ResidualDbm(dbm) if dbm.is_finite() => Some(dbm),
            Background::Unknown => None,
            _ => {
                return Err(SimError::InvalidInput(
                    "Supply a finite residual excluding simulated transmitters",
                ));
            }
        };
        let mut signals = Vec::with_capacity(emissions.len());
        for (i, &frame) in emissions.iter().enumerate() {
            if emissions[..i].iter().any(|other| other.tx == frame.tx) {
                return Err(SimError::InvalidInput(
                    "Duplicate transmitter in receiver window",
                ));
            }
            let arrival = self.arrival(rx, frame)?;
            if arrival.start > interval.start {
                interval.end = interval.end.min(arrival.start);
            } else if arrival.end > interval.start {
                interval.end = interval.end.min(arrival.end);
                let profile = self.profiles[&frame.tx];
                signals.push(Signal {
                    tx: frame.tx,
                    arrival,
                    profile,
                    power: self.received(frame.tx, rx),
                    coupling: coupling(profile, receiver),
                });
            }
        }
        signals.sort_unstable_by_key(|signal| signal.tx);
        Ok(EnergySlice {
            rejection_version: REJECTION_VERSION,
            rx,
            interval,
            receiver,
            residual_dbm,
            signals,
        })
    }
}

/// Per-receiver sweep, rebuilt at clock boundaries. Each arrival end already
/// wakes the clock, so within this window signals can only join the active set.
/// The omitted power is exactly zero over each half-open slice. A different
/// channel, weak power, or absent coupling is never a reason to drop a signal.
pub(super) struct ArrivalIndex {
    pending: Vec<Signal>,
    active: EnergySlice,
    end: Tick,
}

impl ArrivalIndex {
    pub fn build(
        medium: &Medium,
        rx: RadioId,
        window: Range<Tick>,
        emissions: &[Emission],
        background: Background,
    ) -> Result<Option<Self>, SimError> {
        let count = emissions.len();
        if count >= medium.profiles.len() {
            return Ok(None);
        }
        let mut active = medium.slice(rx, window.clone(), &[], background)?;
        let mut pending = Vec::new();
        // One coupling entry per physical spectrum, independent of logical
        // channel and firmware. Retain unknown coefficients verbatim.
        let mut spectrum = Vec::new();
        // Share the precharged 64 KiB receiver scratch with the model.
        const _: () = assert!(
            super::scenario::MAX_RADIOS
                * (2 * size_of::<Signal>() + size_of::<(RadioProfile, Option<f64>)>())
                <= super::limits::RECEIVER_SCRATCH / 4
        );
        if active.signals.try_reserve_exact(count).is_err()
            || pending.try_reserve_exact(count).is_err()
            || spectrum.try_reserve_exact(count).is_err()
        {
            return Ok(None);
        }
        for &frame in emissions {
            let arrival = medium.arrival(rx, frame)?;
            if arrival.end < window.end || arrival.start >= window.end {
                return Ok(None);
            }
            let profile = medium.profiles[&frame.tx];
            let gain = if let Some(&(_, gain)) = spectrum.iter().find(|(p, _)| *p == profile) {
                gain
            } else {
                let gain = coupling(profile, active.receiver);
                spectrum.push((profile, gain));
                gain
            };
            pending.push(Signal {
                tx: frame.tx,
                arrival,
                profile,
                power: medium.received(frame.tx, rx),
                coupling: gain,
            });
        }
        // The overlap check above and a half-duplex transmitter imply at
        // most one frame per transmitter. Guard this private invariant too.
        pending.sort_unstable_by_key(|s| s.tx);
        if pending.windows(2).any(|pair| pair[0].tx == pair[1].tx) {
            return Ok(None);
        }
        pending.sort_unstable_by_key(|s| std::cmp::Reverse(s.arrival.start));
        Ok(Some(Self {
            pending,
            active,
            end: window.end,
        }))
    }

    pub fn advance(&mut self, from: Tick) -> &EnergySlice {
        while self.pending.last().is_some_and(|s| s.arrival.start <= from) {
            if let Some(signal) = self.pending.pop() {
                // Preserve the exact log-domain reduction order, including ties.
                let index = self.active.signals.partition_point(|s| s.tx < signal.tx);
                self.active.signals.insert(index, signal);
            }
        }
        let until = self.pending.last().map_or(self.end, |s| s.arrival.start);
        self.active.interval = from..until;
        #[cfg(test)]
        if self.active.signals.len() > 1 {
            super::oracle_tests::observe(|| super::oracle_tests::Decision::IndexedOverlap);
        }
        &self.active
    }
}

impl EnergySlice {
    /// Sum power in linear units with the same stable log-domain reduction as
    /// headless co-channel interference. None means missing RF evidence.
    pub fn noise_bounds_dbm(&self, excluding: Option<RadioId>) -> Option<(f64, f64)> {
        let mut lower = self.residual_dbm?;
        let mut upper = lower;
        for signal in &self.signals {
            if Some(signal.tx) == excluding {
                continue;
            }
            let (lo, hi) = signal.power.bounds()?;
            let gain = 10. * signal.coupling?.log10();
            lower = sum_power_dbm(lower, lo + gain);
            upper = sum_power_dbm(upper, hi + gain);
        }
        Some((lower, upper))
    }

    /// Desired signal over residual plus all *other* coupled powers.
    /// Receiver acquisition separately tests modem compatibility.
    pub fn sinr_bounds_db(&self, tx: RadioId) -> Option<(f64, f64)> {
        let signal = self.signals.iter().find(|s| s.tx == tx)?;
        signal.coupling?;
        let (lo, hi) = signal.power.bounds()?;
        let (weak, strong) = self.noise_bounds_dbm(Some(tx))?;
        let bounds = (lo - strong, hi - weak);
        (bounds.0.is_finite() && bounds.1.is_finite()).then_some(bounds)
    }

    pub fn sinr_db(&self, tx: RadioId) -> Option<f64> {
        let (lo, hi) = self.sinr_bounds_db(tx)?;
        (lo == hi).then_some(lo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::{prepare, profiles::tests::mixed};
    use crate::{analysis::jobs::CancellationToken, simulation::profiles::RADIO};

    #[test]
    fn simulation_hidden_energy() {
        let scenario = prepare(mixed()).unwrap();
        let paths = [
            ReferencePath::new(1, 3, 300., PowerEvidence::Known(-100.)),
            ReferencePath::new(3, 1, 300., PowerEvidence::Known(-108.)),
            ReferencePath::new(2, 3, 300., PowerEvidence::Known(-104.)),
            ReferencePath::new(4, 3, 300., PowerEvidence::Known(-104.)),
            ReferencePath::new(5, 3, 300., PowerEvidence::Unknown),
        ];
        let input = scenario.radios().with_reference_paths(&paths);
        let medium = build_medium(&input, &CancellationToken::new()).unwrap();
        assert!(matches!(medium.received(1, 3), PowerEvidence::Known(_)));
        assert!(matches!(medium.received(3, 1), PowerEvidence::Known(_)));
        assert_ne!(medium.received(1, 3), medium.received(3, 1));
        assert_eq!(medium.received(5, 3), PowerEvidence::Unknown);
        let frames = [1, 2, 4, 5].map(|tx| Emission {
            tx,
            start: Tick(0),
            end: Tick(56_576),
        });
        let slice = |count| {
            medium
                .slice(
                    3,
                    Tick(1)..Tick(56_577),
                    &frames[..count],
                    Background::ResidualDbm(-120.),
                )
                .unwrap()
        };
        // Both weak sources are below a synthetic -103 dBm viability cut.
        // One leaves 3.89 dB SINR, two leave 0.94 dB. No protocol filtering.
        let one_weak_decoded = slice(2).sinr_db(1).unwrap() >= 3.;
        let two_weak_decoded = slice(3).sinr_db(1).unwrap() >= 3.;
        assert!(one_weak_decoded && !two_weak_decoded);
        assert_eq!(slice(4).sinr_db(1), None);
    }

    #[test]
    fn same_emissions_different_receivers() {
        let scenario = prepare(mixed()).unwrap();
        let paths = [(1, 3, -100.), (2, 3, -100.), (1, 4, -90.), (2, 4, -110.)]
            .map(|(tx, rx, dbm)| ReferencePath::new(tx, rx, 0., PowerEvidence::Known(dbm)));
        let medium = build_medium(
            &scenario.radios().with_reference_paths(&paths),
            &CancellationToken::new(),
        )
        .unwrap();
        let frames = [1, 2].map(|tx| Emission {
            tx,
            start: Tick(0),
            end: Tick(56_576),
        });
        let at = |rx| {
            medium
                .slice(
                    rx,
                    Tick(0)..Tick(113_152),
                    &frames,
                    Background::ResidualDbm(-120.),
                )
                .unwrap()
        };
        let r = at(3);
        assert_eq!(r.interval, Tick(0)..Tick(56_576));
        assert_eq!(r.sinr_db(1), r.sinr_db(2));
        assert!((r.sinr_db(1).unwrap() + 0.0432).abs() < 0.001);
        let q = at(4);
        assert!((q.sinr_db(1).unwrap() - 19.586).abs() < 0.001);
        assert!(q.sinr_db(2).unwrap() < -20.);
    }

    #[test]
    fn boundaries_preserve_uncertainty_and_refuse_double_counting() {
        let scenario = prepare(mixed()).unwrap();
        let paths = [
            ReferencePath::new(1, 3, 149., PowerEvidence::Known(-100.)),
            ReferencePath::new(
                2,
                3,
                150.,
                PowerEvidence::Bounded {
                    lower_dbm: -110.,
                    upper_dbm: -100.,
                },
            ),
        ];
        let input = scenario.radios().with_reference_paths(&paths);
        let cancel = CancellationToken::new();
        let medium = build_medium(&input, &cancel).unwrap();
        let mut frames = [1, 2].map(|tx| Emission {
            tx,
            start: Tick(0),
            end: Tick(4),
        });
        let slice = |start, frames: &[Emission]| {
            medium
                .slice(
                    3,
                    Tick(start)..Tick(8),
                    frames,
                    Background::ResidualDbm(-120.),
                )
                .unwrap()
        };
        let first = slice(0, &frames);
        assert_eq!(first.interval, Tick(0)..Tick(1));
        assert_eq!(first.sinr_db(1), Some(20.));
        let second = slice(1, &frames);
        assert_eq!(second.interval, Tick(1)..Tick(4));
        assert_eq!(second.sinr_db(1), None);
        let (min, max) = second.sinr_bounds_db(1).unwrap();
        assert!((min + 0.0432).abs() < 0.001 && (max - 9.586).abs() < 0.001);
        frames.reverse();
        assert_eq!(slice(1, &frames), second);
        assert_eq!(slice(4, &frames).signals.len(), 1);
        assert!(slice(5, &frames).signals.is_empty());
        assert!(
            medium
                .slice(
                    3,
                    Tick(0)..Tick(1),
                    &frames,
                    Background::IncludesTransmitters
                )
                .is_err()
        );
        assert!(
            medium
                .slice(
                    3,
                    Tick(1)..Tick(2),
                    &[frames[0]; 2],
                    Background::ResidualDbm(-110.)
                )
                .is_err()
        );
        assert!(
            medium
                .slice(
                    3,
                    Tick(1)..Tick(2),
                    &frames,
                    Background::ResidualDbm(f64::NAN)
                )
                .is_err()
        );
        assert!(
            medium
                .arrival(
                    3,
                    Emission {
                        tx: 2,
                        start: Tick(1),
                        end: Tick(u64::MAX)
                    }
                )
                .is_err()
        );
        cancel.cancel();
        assert!(matches!(
            build_medium(&input, &cancel),
            Err(SimError::Canceled)
        ));
    }

    #[test]
    fn rejection_is_explicit_and_cross_sf_is_not_silent() {
        let mut other = RADIO;
        other.spreading_factor = 8;
        assert_eq!(coupling(other, RADIO), Some(0.1));
        other.frequency_hz += 62_500;
        assert_eq!(coupling(other, RADIO), Some(0.05));
        other.bandwidth_hz = 250_000;
        assert_eq!(coupling(other, RADIO), None);
        other = RADIO;
        other.frequency_hz += 125_000;
        assert_eq!(coupling(other, RADIO), None);
        other.frequency_hz = 700_000_000;
        assert_eq!(coupling(other, other), None);
    }

    #[test]
    fn terrain_paths_match_headless_interference_without_graph_pruning() {
        offline_terrain(false);
    }

    #[test]
    #[ignore = "offline simulation terrain preparation timings"]
    fn simulation_terrain_preparation() {
        offline_terrain(true);
    }

    fn offline_terrain(measure: bool) {
        use crate::{
            engine::interference::{BackgroundPolicy, CoChannelInterferer, CoChannelScenario},
            graph::models::NodeProfile,
            headless::{engine::TestEngine, interference, link::LinkEvaluationSettings},
            link_solve::LinkSolve,
        };
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let engine = TestEngine::new();
        let path = engine
            .terrain()
            .cache_dir()
            .join("glo30/Copernicus_DSM_COG_10_N00_00_E000_00_DEM.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.; 4])
            .unwrap();
        drop(encoder);
        let mut config = engine.terrain().config();
        config.enable_3dep = false;
        config.enable_3dep_s3_mirror = false;
        config.enable_glo30 = true;
        config.enable_legacy_skadi_fallback = false;
        engine.terrain().update_config(config);
        let mut settings = LinkEvaluationSettings::snapshot(&engine);
        settings.land_cover.enabled = false;
        settings.propagation.itm_dsm.land_cover_blobs = false;
        let mut nodes: Vec<_> = [0.25, 0.32, 0.30, 0.31, 1.2]
            .into_iter()
            .enumerate()
            .map(|(i, lat)| {
                let mut node = NodeProfile {
                    id: i as u32 + 1,
                    lat,
                    lon: 0.30,
                    ..Default::default()
                }
                .resolve(None);
                node.tx_power_dbm = 14.;
                node
            })
            .collect();
        nodes[1].antenna_directional = true;
        nodes[1].antenna_front_to_back_db = 32.;
        nodes[1].antenna_azimuth_deg = 0.;
        nodes[2].rx_sensitivity_dbm = 0.;
        nodes[3].radio.frequency_hz = Some(915_125_000);
        nodes[0].tx_power_dbm = 9.;
        let cancel = CancellationToken::new();
        let expected = interference::run(
            &engine,
            &interference::ScenarioRequest {
                desired_transmitter: nodes[0].clone(),
                receiver: nodes[2].clone(),
                frequency_mhz: 915.,
                ambient_noise: Default::default(),
                settings: settings.clone(),
                scenario: CoChannelScenario {
                    background_policy: BackgroundPolicy::SelectedFloorExcludesInterferers,
                    interferers: vec![CoChannelInterferer {
                        id: "2".into(),
                        name: "B".into(),
                        transmitter: nodes[1].clone(),
                        overlap_fraction: 1.,
                    }],
                },
            },
            &cancel,
        )
        .unwrap()
        .scenario;
        nodes[0].tx_power_dbm = 14.;
        let mut scenario = mixed();
        scenario.endpoints[0].radio.as_mut().unwrap().tx_power_dbm = Some(9.);
        let scenario = prepare(scenario).unwrap();
        let solve = LinkSolve {
            nodes,
            frequency_mhz: 915.,
            propagation: settings.propagation,
            land_cover_config: settings.land_cover,
            terrain: engine.terrain().clone(),
            land_cover: engine.land_cover().clone(),
            population: engine.population().clone(),
            cache: None,
            target: Some(4),
            snr_marginal_db: 100.,
            ambient_noise: Default::default(),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: String::new(),
            cancel: None,
            saved_links: None,
        };
        let input = scenario.radios().with_link_solve(&solve);
        let medium =
            crate::simulation::prepare_run_medium(&input, &cancel, scenario.scenario().limits)
                .unwrap();
        assert_eq!(medium.missing_path_count(), 8);
        let frozen = scenario.radios().with_prepared_medium(&medium);
        let replay = |snapshot, message| {
            crate::simulation::run_with_snapshot(&scenario, snapshot, message, &cancel).unwrap()
        };
        let original = replay(input, None);
        let selected = replay(frozen, Some(7));
        assert_eq!(original.status, crate::simulation::RunStatus::Reached);
        assert_eq!(original, replay(frozen, None));
        assert!(selected.terrain && selected.propagation_digest.is_some());
        assert_eq!(selected.propagation_digest, original.propagation_digest);
        assert_eq!(selected.recipients, original.recipients);
        assert_eq!(selected.summary, original.summary);
        assert!(selected.trace.iter().all(|row| row.message == 7));

        // Reusing a matrix cannot bypass a new budget or bind a different radio.
        let mut limits = scenario.scenario().limits;
        limits.memory_bytes = 1;
        assert!(matches!(
            crate::simulation::prepare_run_medium(&frozen, &cancel, limits),
            Err(SimError::Exhausted(
                crate::simulation::limits::Exhaustion::Memory
            ))
        ));
        for changed in [true, false] {
            let mut draft = scenario.scenario().clone();
            if changed {
                draft.endpoints[0].radio.as_mut().unwrap().tx_power_dbm = Some(9.5);
            } else {
                draft.endpoints[1].id = 100;
            }
            let changed = prepare(draft).unwrap();
            let invalid = changed.radios().with_prepared_medium(&medium);
            assert!(matches!(
                crate::simulation::run_with_snapshot(&changed, invalid, None, &cancel),
                Err(SimError::InvalidInput(_))
            ));
        }
        if measure {
            let mut samples = [std::time::Duration::ZERO; 5];
            for sample in &mut samples {
                let at = std::time::Instant::now();
                let rebuilt = build_medium(&input, &cancel).unwrap();
                *sample = at.elapsed();
                assert_eq!(rebuilt.received(1, 3), medium.received(1, 3));
            }
            samples.sort_unstable();
            eprintln!("5-radio warm offline terrain, median {:?}", samples[2]);
        }
        assert_eq!(
            medium.received(1, 3),
            PowerEvidence::Known(expected.desired_signal_dbm)
        );
        assert_eq!(
            medium.received(2, 3),
            PowerEvidence::Known(expected.contributions[0].received_power_dbm.unwrap())
        );
        assert!(matches!(medium.received(1, 3), PowerEvidence::Known(_)));
        assert!(matches!(medium.received(3, 1), PowerEvidence::Known(_)));
        assert_ne!(medium.received(1, 3), medium.received(3, 1));
        assert_eq!(medium.received(5, 3), PowerEvidence::Unknown);
        assert!(
            medium
                .path(1, 3)
                .unwrap()
                .terrain
                .as_ref()
                .unwrap()
                .sources
                .contains("GLO-30")
        );
        let frames = [1, 2].map(|tx| Emission {
            tx,
            start: Tick(0),
            end: Tick(56_576),
        });
        let slice = medium
            .slice(
                3,
                Tick(100)..Tick(500),
                &frames,
                Background::ResidualDbm(expected.selected_background_dbm),
            )
            .unwrap();
        assert_eq!(slice.sinr_db(1), expected.sinr_db);
        // Outside the synthetic rejection table. Retain the terrain power,
        // but neither assume isolation nor report a numeric SINR.
        let off_channel = Emission { tx: 4, ..frames[1] };
        assert!(matches!(medium.received(4, 3), PowerEvidence::Known(_)));
        let background = Background::ResidualDbm(-120.);
        let unknown = medium
            .slice(
                3,
                Tick(100)..Tick(500),
                &[frames[0], off_channel],
                background,
            )
            .unwrap();
        assert_eq!(unknown.sinr_db(1), None);
        let mut index = ArrivalIndex::build(
            &medium,
            3,
            unknown.interval.clone(),
            &[off_channel, frames[0]],
            background,
        )
        .unwrap()
        .unwrap();
        assert_eq!(*index.advance(Tick(100)), unknown);
    }
}
