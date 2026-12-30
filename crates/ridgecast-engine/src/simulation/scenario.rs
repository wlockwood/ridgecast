//! Bounded v1 manifests use opaque nonzero stable IDs, microseconds, bytes and dBm.
//! Time starts at zero. Observation starts after warm-up and is half-open.

use super::profiles::{Firmware, PacketClass, RADIO, Rebroadcast, Role};
use serde::{Deserialize, Deserializer, Serialize, de};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt, marker::PhantomData};

pub(super) const MAX_RADIOS: usize = 64;
pub(super) const MAX_MESSAGES: usize = 4096;
const MAX_CACHE: usize = 160;
const MAX_TIME_US: u64 = 600_000_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioV1 {
    pub schema: u16,
    pub ruleset: u16,
    pub seed: u64,
    #[serde(deserialize_with = "bounded::<_, _, MAX_RADIOS>")]
    pub endpoints: Vec<Endpoint>,
    #[serde(deserialize_with = "bounded::<_, _, MAX_MESSAGES>")]
    pub traffic: Vec<Message>,
    pub observation: Observation,
    pub limits: Limits,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub id: u64,
    pub firmware: Firmware,
    pub firmware_digest: [u8; 32],
    pub role: Role,
    pub rebroadcast: Option<Rebroadcast>,
    pub radio: Option<RadioSettings>,
    /// Oldest first. This order affects eviction and is never sorted.
    #[serde(deserialize_with = "bounded::<_, _, MAX_CACHE>")]
    pub initial_seen: Vec<Seen>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Seen {
    MeshCore {
        hash: u64,
    },
    Meshtastic {
        sender: u64,
        packet_id: u32,
        highest_hop_limit: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioSettings {
    pub profile_digest: [u8; 32],
    /// Opaque application channel, independent of the physical carrier.
    pub channel: u64,
    /// None inherits the pinned default. Explicit values remain overrides even if equal.
    pub tx_power_dbm: Option<f64>,
}

impl RadioSettings {
    pub fn effective_tx_dbm(self) -> f64 {
        self.tx_power_dbm.unwrap_or(f64::from(RADIO.default_tx_dbm))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: u64,
    pub source: u64,
    #[serde(deserialize_with = "bounded::<_, _, MAX_RADIOS>")]
    pub recipients: Vec<u64>,
    /// Explicit unaddressed group load in ruleset 2. Existing manifests omit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    pub packet: PacketClass,
    /// Ruleset 2 only. Omission keeps ruleset 1 canonical hashes stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<DirectSettings>,
    /// MeshCore prefix plus text or Meshtastic encoded payload excluding radio header.
    pub payload_bytes: u16,
    pub at_us: u64,
    pub deadline_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DirectSettings {
    MeshCore {
        /// Missing uses the current contact path or discovery. Empty is zero-hop.
        #[serde(default, deserialize_with = "optional_path")]
        path: Option<Vec<u8>>,
        retry: CompanionRetry,
    },
    Meshtastic {
        /// Missing uses learned state. Zero explicitly clears the preference.
        next_hop: Option<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionRetry {
    None,
    Repeat,
    Rediscover,
}

fn optional_path<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Vec<u8>>, D::Error> {
    #[derive(Deserialize)]
    struct Hashes(#[serde(deserialize_with = "bounded::<_, _, 63>")] Vec<u8>);
    Ok(Option::<Hashes>::deserialize(de)?.map(|h| h.0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub start_us: u64,
    pub end_us: u64,
    pub drain_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub events: u32,
    pub pending_events: u32,
    pub trace_rows: u32,
    pub memory_bytes: u64,
    pub work_units: u64,
}

// Development ceilings. The scheduler will account for runtime usage.
impl Default for Limits {
    fn default() -> Self {
        Self {
            events: 1_000_000,
            pending_events: 100_000,
            trace_rows: 100_000,
            memory_bytes: 256 * 1024 * 1024,
            work_units: 64_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimError {
    Canceled,
    Exhausted(super::limits::Exhaustion),
    InvalidInput(&'static str),
    InvalidEndpoint(u64, &'static str),
    InvalidMessage(u64, &'static str),
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => f.write_str("Simulation canceled"),
            Self::Exhausted(reason) => write!(f, "Simulation limit reached: {reason:?}"),
            Self::InvalidInput(reason) => f.write_str(reason),
            Self::InvalidEndpoint(id, reason) => write!(f, "Endpoint {id}: {reason}"),
            Self::InvalidMessage(id, reason) => write!(f, "Message {id}: {reason}"),
        }
    }
}

impl std::error::Error for SimError {}

/// No mutable access to the validated manifest or its canonical SHA-256.
#[derive(Clone, Debug)]
pub struct PreparedScenario {
    scenario: std::sync::Arc<ScenarioV1>,
    digest: [u8; 32],
    paths: std::sync::Arc<[super::medium::ReferencePath]>,
    /// Local study channel membership for MeshCore repeaters, in endpoint order.
    pub(super) repeater_group_listeners: [bool; MAX_RADIOS],
}

impl PreparedScenario {
    pub fn scenario(&self) -> &ScenarioV1 {
        &self.scenario
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn radios(&self) -> RadioSnapshot<'_> {
        RadioSnapshot::new(&self.scenario.endpoints).with_reference_paths(&self.paths)
    }

    /// Bind a synthetic matrix separately from the canonical scenario digest.
    /// The worker checks each direction and power before scheduling traffic.
    pub fn with_reference_paths(
        mut self,
        paths: Vec<super::medium::ReferencePath>,
    ) -> Result<Self, SimError> {
        let n = self.scenario.endpoints.len();
        if paths.len() != n * (n - 1) {
            return Err(SimError::InvalidInput(
                "Supply a range for each directional path. Use unknown power for missing predictions.",
            ));
        }
        self.paths = paths.into();
        Ok(self)
    }
}

/// Includes repeaters and interferers even when absent from all recipient lists.
#[derive(Clone, Copy)]
pub struct RadioSnapshot<'a> {
    endpoints: &'a [Endpoint],
    pub(super) source: super::propagation::Source<'a>,
}

impl fmt::Debug for RadioSnapshot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RadioSnapshot")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

impl<'a> RadioSnapshot<'a> {
    fn new(endpoints: &'a [Endpoint]) -> Self {
        Self {
            endpoints,
            source: super::propagation::Source::Reference(&[]),
        }
    }

    pub fn endpoints(&self) -> &'a [Endpoint] {
        self.endpoints
    }

    pub fn endpoint(&self, id: u64) -> Option<&'a Endpoint> {
        self.endpoint_index(id).map(|i| &self.endpoints[i])
    }

    fn endpoint_index(&self, id: u64) -> Option<usize> {
        self.endpoints
            .binary_search_by_key(&id, |node| node.id)
            .ok()
    }
}

/// Validate an offline study. This does not authorize execution of an unverified policy.
pub fn prepare(mut input: ScenarioV1) -> Result<PreparedScenario, SimError> {
    use SimError::InvalidInput;
    if input.schema != 1 || !matches!(input.ruleset, 1 | 2) {
        return Err(InvalidInput(
            "Unsupported scenario schema or engine ruleset",
        ));
    }
    if !(1..=MAX_RADIOS).contains(&input.endpoints.len()) || input.traffic.len() > MAX_MESSAGES {
        return Err(InvalidInput(
            "Expected 1–64 radios and at most 4096 messages",
        ));
    }
    let window = input.observation;
    if window.start_us >= window.end_us
        || window
            .end_us
            .checked_add(window.drain_us)
            .is_none_or(|end| end > MAX_TIME_US)
    {
        return Err(InvalidInput("Invalid observation window or drain interval"));
    }
    let limits = input.limits;
    let cap = Limits::default();
    if !(1..=cap.events).contains(&limits.events)
        || !(1..=cap.pending_events).contains(&limits.pending_events)
        || limits.trace_rows > cap.trace_rows
        || !(1..=cap.memory_bytes).contains(&limits.memory_bytes)
        || !(1..=cap.work_units).contains(&limits.work_units)
    {
        return Err(InvalidInput("Invalid simulation resource limits"));
    }

    input.endpoints.sort_unstable_by_key(|e| e.id);
    let mut previous = 0;
    for endpoint in &mut input.endpoints {
        if endpoint.id == previous {
            return Err(SimError::InvalidEndpoint(
                endpoint.id,
                "Zero or duplicate ID",
            ));
        }
        previous = endpoint.id;
        validate_endpoint(endpoint)?;
    }

    let radios = RadioSnapshot::new(&input.endpoints);
    let mut ids = BTreeSet::new();
    let mut repeater_group_listeners = [false; MAX_RADIOS];
    for message in &mut input.traffic {
        if message.id == 0 || !ids.insert(message.id) {
            return Err(SimError::InvalidMessage(message.id, "Zero or duplicate ID"));
        }
        validate_message(
            message,
            &radios,
            window.end_us,
            input.ruleset,
            &mut repeater_group_listeners,
        )?;
    }
    input.traffic.sort_unstable_by_key(|m| (m.at_us, m.id));
    // Struct order, fixed units, normalized zero, no maps and finite powers only.
    let encoded = serde_json::to_vec(&input).map_err(|_| InvalidInput("Cannot encode scenario"))?;
    let mut digest = Sha256::new().chain_update(encoded);
    if input.ruleset == 2 {
        for firmware in super::profiles::FIRMWARE {
            if input.endpoints.iter().any(|node| node.firmware == firmware) {
                digest.update(firmware.direct_digest());
            }
        }
    }
    Ok(PreparedScenario {
        scenario: input.into(),
        paths: Default::default(),
        digest: digest.finalize().into(),
        repeater_group_listeners,
    })
}

fn validate_endpoint(node: &mut Endpoint) -> Result<(), SimError> {
    let invalid = |reason| SimError::InvalidEndpoint(node.id, reason);
    if !node.capabilities().specified {
        return Err(invalid(
            "Unsupported firmware digest, role or rebroadcast setting",
        ));
    }
    let radio = node
        .radio
        .as_mut()
        .ok_or(invalid("Missing radio settings"))?;
    if radio.profile_digest != RADIO.digest() || radio.channel == 0 {
        return Err(invalid("Unknown radio profile or missing channel"));
    }
    if !(-100.0..=100.0).contains(&radio.effective_tx_dbm()) {
        return Err(invalid("Expected finite transmit power within ±100 dBm"));
    }
    if radio.tx_power_dbm == Some(0.0) {
        radio.tx_power_dbm = Some(0.0);
    }
    if node.initial_seen.len() > MAX_CACHE {
        return Err(invalid("Oversized initial cache"));
    }
    let mut keys = BTreeSet::new();
    for item in &node.initial_seen {
        let key = match (node.firmware, *item) {
            (Firmware::MeshCore118, Seen::MeshCore { hash }) if hash != 0 => (hash, 0),
            (
                Firmware::Meshtastic2716,
                Seen::Meshtastic {
                    sender,
                    packet_id,
                    highest_hop_limit,
                },
            ) if sender != 0 && packet_id != 0 && highest_hop_limit <= 3 => (sender, packet_id),
            _ => return Err(invalid("Invalid cache entry for firmware")),
        };
        if !keys.insert(key) {
            return Err(invalid("Duplicate initial cache entry"));
        }
    }
    Ok(())
}

fn validate_message(
    message: &mut Message,
    radios: &RadioSnapshot<'_>,
    end_us: u64,
    ruleset: u16,
    repeater_group_listeners: &mut [bool; MAX_RADIOS],
) -> Result<(), SimError> {
    let invalid = |reason| SimError::InvalidMessage(message.id, reason);
    if message.at_us >= end_us || message.deadline_us <= message.at_us {
        return Err(invalid("Invalid creation time or deadline"));
    }
    let source = radios
        .endpoint(message.source)
        .ok_or(invalid("Unknown sender"))?;
    if message.packet == PacketClass::Broadcast && message.id > u64::from(u32::MAX) {
        return Err(invalid("Broadcast requires a 32-bit packet ID"));
    }
    let packet_ok = match (&message.direct, message.packet, source.firmware) {
        (
            Some(DirectSettings::MeshCore { path, .. }),
            PacketClass::Direct,
            Firmware::MeshCore118,
        ) => {
            ruleset == 2
                && message.recipients.len() == 1
                && path.as_ref().is_none_or(|p| p.len() <= 63)
        }
        (
            Some(DirectSettings::Meshtastic { .. }),
            PacketClass::Direct,
            Firmware::Meshtastic2716,
        ) => ruleset == 2 && message.recipients.len() == 1 && message.id <= u64::from(u32::MAX),
        (None, packet, firmware) => firmware.packet() == packet,
        _ => false,
    };
    if !packet_ok {
        return Err(invalid("Unsupported packet class"));
    }
    let payload_ok = match source.firmware {
        Firmware::MeshCore118 => (1..=160).contains(&message.payload_bytes),
        Firmware::Meshtastic2716 => (1..=239).contains(&message.payload_bytes),
    };
    if !payload_ok
        || message.recipients.len() > MAX_RADIOS
        || message.background != message.recipients.is_empty()
        || (message.background && ruleset != 2)
    {
        return Err(invalid("Invalid payload length or recipient count"));
    }
    message.recipients.sort_unstable();
    let mut previous = 0;
    for &id in &message.recipients {
        let index = radios
            .endpoint_index(id)
            .ok_or(invalid("Unknown recipient"))?;
        let receiver = &radios.endpoints()[index];
        if id == previous || id == source.id || receiver.firmware != source.firmware {
            return Err(invalid("Duplicate, self or incompatible recipient"));
        }
        if message.packet == PacketClass::GroupFlood && receiver.role == Role::SimpleRepeater {
            repeater_group_listeners[index] = true;
        }
        previous = id;
    }
    Ok(())
}

/// Ignore untrusted size hints and cap each nested allocation during parsing.
/// Programmatic inputs are independently checked before sorting or hashing.
pub fn bounded<'de, D, T, const MAX: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> de::Visitor<'de> for Bounded<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {N} entries")
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut values = Vec::new();
            while let Some(item) = seq.next_element()? {
                if values.len() == N {
                    return Err(de::Error::invalid_length(N + 1, &self));
                }
                values.push(item);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(Bounded::<T, MAX>(PhantomData))
}
