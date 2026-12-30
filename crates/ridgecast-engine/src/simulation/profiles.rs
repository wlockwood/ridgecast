//! Pinned source models. Specification permits preparation of an offline input.
//! Only an implemented policy with passing trace fixtures can be selected to run.

use super::scenario::Endpoint;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Firmware {
    #[serde(rename = "meshcore-1.18.0")]
    MeshCore118,
    #[serde(rename = "meshtastic-2.7.16.a597230")]
    Meshtastic2716,
}

/// The closed registry is independent of the user's network configuration.
pub const FIRMWARE: [Firmware; 2] = [Firmware::MeshCore118, Firmware::Meshtastic2716];

/// Release blocklist. Record a regression by immutable revision before shipping.
/// Leave the profile in FIRMWARE for historical manifests and diagnostics.
const REGRESSED: &[Firmware] = &[];

#[cfg(test)]
thread_local! {
    pub(super) static TEST_REGRESSED: std::cell::Cell<&'static [Firmware]> = const {std::cell::Cell::new(REGRESSED)};
}

impl Firmware {
    pub fn revision(self) -> &'static str {
        match self {
            Self::MeshCore118 => "81dbae592ffad40b4212bc0b37e82b38da08f4bc",
            Self::Meshtastic2716 => "a59723030a7e15ab53b6fd1cb264ba2eebd4ed46",
        }
    }

    pub fn packet(self) -> PacketClass {
        match self {
            Self::MeshCore118 => PacketClass::GroupFlood,
            Self::Meshtastic2716 => PacketClass::Broadcast,
        }
    }

    /// Bind the build choices, rules and divergences to the exact source revision.
    /// Normalize Git checkout line endings before hashing on Windows.
    pub fn digest(self) -> [u8; 32] {
        let matrix = match self {
            Self::MeshCore118 => include_str!("fixtures/profiles/meshcore.md"),
            Self::Meshtastic2716 => include_str!("fixtures/profiles/meshtastic.md"),
        };
        Sha256::new()
            .chain_update(self.revision())
            .chain_update(matrix.replace("\r\n", "\n"))
            .finalize()
            .into()
    }

    /// Supplement to the immutable flood matrix for ruleset 2.
    pub fn direct_digest(self) -> [u8; 32] {
        let matrix = match self {
            Self::MeshCore118 => include_str!("fixtures/direct/meshcore.md"),
            Self::Meshtastic2716 => include_str!("fixtures/direct/meshtastic.md"),
        };
        Sha256::new()
            .chain_update(self.revision())
            .chain_update(matrix.replace("\r\n", "\n"))
            .finalize()
            .into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Companion,
    SimpleRepeater,
    Client,
    Router,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PacketClass {
    GroupFlood,
    Broadcast,
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rebroadcast {
    All,
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub specified: bool,
    pub implemented: bool,
    pub fixture_verified: bool,
    pub field_evaluated: bool,
}

impl Endpoint {
    pub fn direct_capabilities(&self) -> Capabilities {
        let tested = match self.firmware {
            Firmware::MeshCore118 => [
                0xC1, 0x57, 0x43, 0x6D, 0x46, 0x41, 0xE2, 0x74, 0xFE, 0xAB, 0x9F, 0x24, 0x95, 0x9A,
                0x15, 0x41, 0x6E, 0xA4, 0x21, 0x08, 0x3D, 0x19, 0x47, 0x96, 0x71, 0x30, 0x61, 0x53,
                0x19, 0x86, 0x14, 0xF1,
            ],
            Firmware::Meshtastic2716 => [
                0x39, 0xF7, 0xDC, 0x84, 0x34, 0x32, 0xF1, 0x5C, 0xCE, 0x05, 0xAD, 0x56, 0xE6, 0x90,
                0x15, 0x48, 0x4D, 0xF4, 0x43, 0x4F, 0xF6, 0xA3, 0x61, 0x75, 0x06, 0xE8, 0xA1, 0x89,
                0xA1, 0xDC, 0x80, 0x61,
            ],
        };
        let mut status = self.capabilities();
        status.fixture_verified &= self.firmware.direct_digest() == tested;
        status
    }

    /// Base flood profile and configured role.
    pub fn capabilities(&self) -> Capabilities {
        #[cfg(test)]
        let regressed = TEST_REGRESSED.get();
        #[cfg(not(test))]
        let regressed = REGRESSED;
        let specified = matches!(
            (self.firmware, self.role, self.rebroadcast),
            (
                Firmware::MeshCore118,
                Role::Companion | Role::SimpleRepeater,
                None
            ) | (
                Firmware::Meshtastic2716,
                Role::Client | Role::Router,
                Some(Rebroadcast::All)
            )
        ) && self.firmware_digest == self.firmware.digest();
        // Freeze qualification to the exact rule matrices replayed in S6.
        // Editing a matrix or adding another version requires a fresh replay.
        let verified_digest = match self.firmware {
            Firmware::MeshCore118 => [
                0x6F, 0x08, 0xCB, 0x3C, 0x37, 0xA2, 0xFF, 0xA1, 0x00, 0x8F, 0xE0, 0x90, 0x7B, 0xA3,
                0xED, 0x15, 0x76, 0xEA, 0x66, 0x63, 0x73, 0x6D, 0x17, 0x72, 0x65, 0x6A, 0x04, 0x44,
                0x05, 0xD8, 0x1C, 0x2A,
            ],
            Firmware::Meshtastic2716 => [
                0x03, 0xCE, 0xE5, 0x1F, 0x70, 0x21, 0x2D, 0x6E, 0xF4, 0x3C, 0x88, 0xE1, 0x7C, 0x33,
                0x1E, 0xC5, 0x94, 0x14, 0xD8, 0x0E, 0xF9, 0x05, 0xBD, 0x17, 0xA1, 0x14, 0x56, 0xE1,
                0xC4, 0x76, 0xBB, 0xE9,
            ],
        };
        Capabilities {
            specified,
            implemented: specified,
            fixture_verified: specified
                && self.firmware_digest == verified_digest
                && !regressed.contains(&self.firmware),
            field_evaluated: false,
        }
    }

    /// Field evaluation is a separate evidence grade, even after fixture verification.
    pub fn selectable_profile(&self) -> Option<Firmware> {
        let status = self.capabilities();
        (status.specified
            && status.implemented
            && status.fixture_verified
            && self.radio.is_some_and(|r| {
                r.channel != 0
                    && r.profile_digest == RADIO.digest()
                    && (-100.0..=100.0).contains(&r.effective_tx_dbm())
            }))
        .then_some(self.firmware)
    }
}

/// Independent synthetic modem v1, shared by both families. No device calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioProfile {
    pub frequency_hz: u32,
    pub bandwidth_hz: u32,
    pub spreading_factor: u8,
    pub coding_rate_denominator: u8,
    pub explicit_header: bool,
    pub crc: bool,
    pub preamble_symbols: u8,
    pub low_data_rate_optimization: bool,
    pub default_tx_dbm: i8,
}

pub const RADIO: RadioProfile = RadioProfile {
    frequency_hz: 915_000_000,
    bandwidth_hz: 125_000,
    spreading_factor: 7,
    coding_rate_denominator: 5,
    explicit_header: true,
    crc: true,
    preamble_symbols: 8,
    low_data_rate_optimization: false,
    default_tx_dbm: 14,
};

impl RadioProfile {
    pub fn digest(self) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"ridgecast/synthetic-lora/v1")
            .chain_update(self.frequency_hz.to_be_bytes())
            .chain_update(self.bandwidth_hz.to_be_bytes())
            .chain_update([
                self.spreading_factor,
                self.coding_rate_denominator,
                self.explicit_header.into(),
                self.crc.into(),
                self.preamble_symbols,
                self.low_data_rate_optimization.into(),
                self.default_tx_dbm as u8,
            ])
            .finalize()
            .into()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::simulation::scenario::*;

    pub(crate) fn mixed() -> ScenarioV1 {
        let endpoint = |id, profile: Firmware, role, rebroadcast| Endpoint {
            id,
            firmware: profile,
            firmware_digest: profile.digest(),
            role,
            rebroadcast,
            radio: Some(RadioSettings {
                profile_digest: RADIO.digest(),
                channel: 1,
                tx_power_dbm: None,
            }),
            initial_seen: vec![],
        };
        ScenarioV1 {
            schema: 1,
            ruleset: 1,
            seed: 12,
            endpoints: vec![
                endpoint(1, Firmware::MeshCore118, Role::Companion, None),
                endpoint(2, Firmware::MeshCore118, Role::SimpleRepeater, None),
                endpoint(3, Firmware::MeshCore118, Role::Companion, None),
                endpoint(
                    4,
                    Firmware::Meshtastic2716,
                    Role::Client,
                    Some(Rebroadcast::All),
                ),
                endpoint(
                    5,
                    Firmware::Meshtastic2716,
                    Role::Router,
                    Some(Rebroadcast::All),
                ),
            ],
            traffic: vec![
                Message {
                    id: 7,
                    source: 1,
                    recipients: vec![3],
                    background: false,
                    packet: PacketClass::GroupFlood,
                    direct: None,
                    payload_bytes: 8,
                    at_us: 0,
                    deadline_us: 1_000_000,
                },
                Message {
                    id: 8,
                    source: 4,
                    recipients: vec![5],
                    background: false,
                    packet: PacketClass::Broadcast,
                    direct: None,
                    payload_bytes: 4,
                    at_us: 0,
                    deadline_us: 1_000_000,
                },
            ],
            observation: Observation {
                start_us: 0,
                end_us: 2_000_000,
                drain_us: 0,
            },
            limits: Limits::default(),
        }
    }

    fn changed(edit: impl FnOnce(&mut ScenarioV1)) -> Result<PreparedScenario, SimError> {
        let mut scenario = mixed();
        edit(&mut scenario);
        prepare(scenario)
    }

    #[test]
    fn simulation_profile_contract() {
        let unsupported_role = changed(|s| s.endpoints[0].role = Role::Router);
        let unknown_profile = changed(|s| s.endpoints[0].firmware_digest[0] ^= 1);
        assert!(unsupported_role.is_err() && unknown_profile.is_err());
        assert!(changed(|s| s.schema = 2).is_err());
        assert!(changed(|s| s.ruleset = 0).is_err());
        assert!(changed(|s| s.traffic[0].packet = PacketClass::Direct).is_err());
        assert!(changed(|s| s.traffic[0].source = 2).is_ok());
        assert!(changed(|s| s.traffic[0].recipients = vec![2]).is_ok());
        assert!(changed(|s| s.traffic[0].recipients = vec![4]).is_err());
        assert!(changed(|s| s.endpoints[4].rebroadcast = None).is_err());
        assert!(changed(|s| s.endpoints[1].radio = None).is_err());
        assert!(
            changed(|s| s.endpoints[1].radio.as_mut().unwrap().profile_digest[0] ^= 1).is_err()
        );
        assert!(changed(|s| s.endpoints[2].id = 2).is_err());
        for power in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                changed(|s| s.endpoints[0].radio.as_mut().unwrap().tx_power_dbm = Some(power))
                    .is_err()
            );
        }
        assert!(changed(|s| s.observation.end_us = 600_000_001).is_err());
        assert!(changed(|s| s.limits.events = 1_000_001).is_err());
        assert!(changed(|s| s.limits.trace_rows = 100_001).is_err());
        let expected = mixed();
        let prepared = prepare(expected.clone()).unwrap();
        assert_eq!(prepared.radios().endpoints(), expected.endpoints);
        assert_eq!(prepared.scenario(), &expected);
        for node in &expected.endpoints {
            let flags = node.capabilities();
            assert!(flags.specified);
            assert!(flags.implemented && flags.fixture_verified && !flags.field_evaluated);
            assert_eq!(node.selectable_profile(), Some(node.firmware));
            let mut changed = node.clone();
            changed.radio.as_mut().unwrap().profile_digest[0] ^= 1;
            assert!(changed.selectable_profile().is_none());
            let mut changed = node.clone();
            changed.firmware_digest[0] ^= 1;
            assert!(changed.selectable_profile().is_none());
            let mut changed = node.clone();
            changed.rebroadcast = Some(Rebroadcast::Disabled);
            assert!(changed.selectable_profile().is_none());
        }
    }

    #[test]
    fn simulation_profile_contract_canonical_hash() {
        let original = prepare(mixed()).unwrap();
        let permuted = changed(|s| {
            s.endpoints.reverse();
            s.traffic.reverse();
        })
        .unwrap();
        assert_eq!(original.digest(), permuted.digest());
        assert_ne!(
            original.digest(),
            changed(|s| s.seed += 1).unwrap().digest()
        );
        let with_power = |power| {
            changed(|s| s.endpoints[0].radio.as_mut().unwrap().tx_power_dbm = Some(power)).unwrap()
        };
        assert_eq!(with_power(0.0).digest(), with_power(-0.0).digest());
        assert_ne!(original.digest(), with_power(14.0).digest());
        let roundtrip =
            serde_json::from_slice(&serde_json::to_vec(original.scenario()).unwrap()).unwrap();
        assert_eq!(original.digest(), prepare(roundtrip).unwrap().digest());
    }

    #[test]
    fn simulation_profile_contract_input_bounds() {
        let mut big = mixed();
        while big.endpoints.len() < 65 {
            let mut next = big.endpoints[0].clone();
            next.id = big.endpoints.len() as u64 + 1;
            big.endpoints.push(next);
        }
        let encoded = serde_json::to_vec(&big).unwrap();
        assert!(serde_json::from_slice::<ScenarioV1>(&encoded).is_err());
        assert!(prepare(big).is_err());
        assert!(changed(|s| s.traffic[1].id = 7).is_err());
        assert!(changed(|s| s.traffic[0].recipients = vec![3, 3]).is_err());
        assert!(changed(|s| s.traffic[0].recipients = vec![42]).is_err());
        assert!(changed(|s| s.traffic[0].payload_bytes = 65535).is_err());
        assert!(changed(|s| s.observation.drain_us = u64::MAX).is_err());
    }

    #[test]
    fn simulation_profile_contract_nested_limits() {
        let parses = |s: &ScenarioV1| {
            serde_json::from_slice::<ScenarioV1>(&serde_json::to_vec(s).unwrap()).is_ok()
        };
        let mut s = mixed();
        s.traffic.resize(4096, s.traffic[0].clone());
        assert!(parses(&s));
        s.traffic.push(s.traffic[0].clone());
        assert!(!parses(&s));

        let mut s = mixed();
        s.traffic[0].recipients = vec![3; 64];
        assert!(parses(&s));
        s.traffic[0].recipients.push(3);
        assert!(!parses(&s));

        let mut s = mixed();
        s.endpoints[1].initial_seen = (1..=160).map(|hash| Seen::MeshCore { hash }).collect();
        assert!(parses(&s));
        s.endpoints[1]
            .initial_seen
            .push(Seen::MeshCore { hash: 161 });
        assert!(!parses(&s));
    }

    #[test]
    fn simulation_profile_contract_provenance() {
        let mut unknown = serde_json::to_value(mixed()).unwrap();
        unknown["endpoints"][0]["firmware"] = "meshcore-1.19.0".into();
        assert!(serde_json::from_value::<ScenarioV1>(unknown).is_err());
        for (family, fixture) in [
            (
                Firmware::MeshCore118,
                include_str!("fixtures/profiles/meshcore.json"),
            ),
            (
                Firmware::Meshtastic2716,
                include_str!("fixtures/profiles/meshtastic.json"),
            ),
        ] {
            // Check the replay inputs and pins independently of future S6 behavior tests.
            let trace: serde_json::Value = serde_json::from_str(fixture).unwrap();
            assert_eq!(trace["revision"], family.revision());
            assert_eq!(
                trace["mode"],
                serde_json::to_value(family.packet()).unwrap()
            );
            let events = trace["input"]["events"].as_array().unwrap();
            let expected = trace["expected"].as_array().unwrap();
            assert!(!expected.is_empty());
            let mut last = 0;
            for action in expected {
                let index = action["event"].as_u64().unwrap();
                assert!(index >= last && index < events.len() as u64);
                assert_eq!(action["identity"], trace["input"]["identity"]);
                last = index;
            }
        }
    }

    #[test]
    fn simulation_profile_contract_cache_and_interferer() {
        let cached = |hash| Seen::MeshCore { hash };
        let initial = changed(|s| {
            s.endpoints[1].initial_seen = vec![cached(2), cached(3)];
            s.traffic.pop();
        })
        .unwrap();
        let reversed = changed(|s| {
            s.endpoints[1].initial_seen = vec![cached(3), cached(2)];
            s.traffic.pop();
        })
        .unwrap();
        assert_ne!(initial.digest(), reversed.digest());
        assert_eq!(initial.radios().endpoint(5).unwrap().role, Role::Router);
        assert!(changed(|s| s.endpoints[1].initial_seen = vec![cached(1), cached(1)]).is_err());
        assert!(changed(|s| s.endpoints[3].initial_seen = vec![cached(1)]).is_err());
        assert!(
            changed(|s| s.endpoints[1].initial_seen = (1..=161).map(cached).collect()).is_err()
        );
    }
}
