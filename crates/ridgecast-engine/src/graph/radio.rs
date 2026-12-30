//! A site is a group of independently addressable transceivers. Legacy nodes
//! have no group, even when their coordinates happen to coincide.
use super::models::{NodeProfile, NodeType};
use super::repeater::{Access, Repeater};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MAX_SITE_RADIOS: usize = 64;

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Radio {
    pub site: Option<u32>,
    /// Simplex modeling channel in integer Hz. None uses the project center.
    pub frequency_hz: Option<u64>,
    /// Schedules one peer channel at a time. Still one half-duplex radio.
    pub follow_peer: bool,
    pub access: Option<Access>,
    pub locked: bool,
}

impl Radio {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub fn mhz(self, network: f64) -> f64 {
        self.frequency_hz.map_or(network, |f| f as f64 / 1e6)
    }
    pub fn hz(self, network: f64) -> u64 {
        self.frequency_hz
            .unwrap_or_else(|| (network * 1e6).round() as u64)
    }
    pub fn colocated(self, other: Self) -> bool {
        self.site.is_some() && self.site == other.site
    }
    /// Tones coordinate squelch, never physical isolation. Two agile peers
    /// rendezvous at the network frequency.
    pub fn pair_mhz(self, other: Self, network: f64) -> Option<f64> {
        if self.colocated(other) {
            return None;
        }
        match (self.follow_peer, other.follow_peer) {
            (true, true) => Some(network),
            (true, false) => Some(other.mhz(network)),
            (false, true) => Some(self.mhz(network)),
            _ if self.hz(network) == other.hz(network) => Some(
                self.frequency_hz
                    .map_or_else(|| other.mhz(network), |f| f as f64 / 1e6),
            ),
            _ => None,
        }
    }
    pub fn validate(self) -> Result<(), String> {
        let hz = self.frequency_hz.unwrap_or(100_000_000);
        if !(20_000_000..=6_000_000_000).contains(&hz) {
            return Err("Radio frequency must be 20 through 6000 MHz.".into());
        }
        Repeater {
            input_hz: hz,
            output_hz: hz,
            access: self.access.unwrap_or_default(),
        }
        .validate()
    }
}

pub fn validate_sites<'a>(nodes: impl IntoIterator<Item = &'a NodeProfile>) -> Result<(), String> {
    let mut sites = HashMap::new();
    for node in nodes {
        node.radio
            .validate()
            .map_err(|e| format!("Radio #{}: {e}", node.id))?;
        if let Some(site) = node.radio.site {
            let (lat, lon, count) = sites.entry(site).or_insert((node.lat, node.lon, 0));
            *count += 1;
            if *lat != node.lat
                || *lon != node.lon
                || *count > MAX_SITE_RADIOS
                || node.node_type == NodeType::Marker
            {
                return Err(format!(
                    "Site {site} must have one location and at most {MAX_SITE_RADIOS} radios, without markers."
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_radio_is_implicit_and_tower_members_must_share_a_location() {
        let legacy = serde_json::to_value(NodeProfile::default()).unwrap();
        assert!(legacy.get("radio").is_none());
        let mut n: NodeProfile = serde_json::from_value(legacy).unwrap();
        assert_eq!(n.radio.mhz(915.), 915.);
        n.radio.site = Some(42);
        let mut other = n.clone();
        other.radio.frequency_hz = Some(440_000_000);
        assert_eq!(n.radio.pair_mhz(other.radio, 440.), None);
        assert!(validate_sites([&n, &other]).is_ok());
        other.lon += 0.02;
        assert!(validate_sites([&n, &other]).is_err());
        other.radio.frequency_hz = Some(0);
        assert!(validate_sites([&other]).is_err());
    }
}
