//! LoRa explicit header, payload CRC and automatic low data rate optimization.
//! The packet length is the entire radio payload, including protocol overhead.
use serde::{Deserialize, Serialize};

/// Supported modem bandwidths in Hz. Keep integers in project files.
pub const BANDWIDTHS: [u32; 6] = [15_625, 31_250, 62_500, 125_000, 250_000, 500_000];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoRaPhy {
    pub spreading_factor: u8,
    pub bandwidth_hz: u32,
    /// Coding rate is 4 / denominator.
    pub coding_denominator: u8,
    pub preamble_symbols: u16,
    pub payload_bytes: u8,
    /// Includes relays, retries and acknowledgments if modeled by the user.
    pub transmissions_per_hour: u32,
    pub hop_limit: u8,
    pub extra_delay_ms: u32,
}

pub(crate) fn deserialize_optional<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LoRaPhy>, D::Error> {
    let value = Option::<LoRaPhy>::deserialize(deserializer)?;
    if let Some(parameters) = value {
        parameters.validate().map_err(serde::de::Error::custom)?;
    }
    Ok(value)
}

impl LoRaPhy {
    /// Starter values. The packet size, sending rate and hop budget are
    /// editable planning examples independent of any firmware release.
    pub const MESHTASTIC: Self = Self {
        spreading_factor: 11,
        bandwidth_hz: 250_000,
        coding_denominator: 5,
        preamble_symbols: 16,
        payload_bytes: 32,
        transmissions_per_hour: 12,
        hop_limit: 3,
        extra_delay_ms: 0,
    };
    pub const MESHCORE: Self = Self {
        spreading_factor: 8,
        bandwidth_hz: 62_500,
        coding_denominator: 5,
        preamble_symbols: 32,
        ..Self::MESHTASTIC
    };

    pub fn validate(self) -> Result<(), &'static str> {
        if !(7..=12).contains(&self.spreading_factor)
            || !BANDWIDTHS.contains(&self.bandwidth_hz)
            || !(5..=8).contains(&self.coding_denominator)
            || self.preamble_symbols < 6
            || self.payload_bytes == 0
            || self.hop_limit == 0
            || self.transmissions_per_hour > 3_600_000
            || self.extra_delay_ms > 3_600_000
        {
            return Err(
                "Invalid LoRa configuration. Check SF, bandwidth, coding rate, packet size, preamble, traffic, hop limit and delay.",
            );
        }
        Ok(())
    }

    /// Semtech SX1276 datasheet §4.1.1.7. Symbol duration is 2^SF / BW.
    /// The CRC contributes 16 bits and the explicit header leaves IH=0.
    pub fn airtime_ms(self) -> Option<f64> {
        self.validate().ok()?;
        let sf = u32::from(self.spreading_factor);
        let symbol_ms = f64::from(1u32 << sf) * 1000. / f64::from(self.bandwidth_hz);
        let de = u32::from(symbol_ms > 16.);
        let bits = (8 * u32::from(self.payload_bytes) + 28 + 16).saturating_sub(4 * sf);
        let blocks = bits.div_ceil(4 * (sf - 2 * de));
        let payload = 8 + blocks * u32::from(self.coding_denominator);
        Some((f64::from(self.preamble_symbols) + 4.25 + f64::from(payload)) * symbol_ms)
    }

    pub fn latency_ms(self) -> Option<f32> {
        Some((self.airtime_ms()? + f64::from(self.extra_delay_ms)) as f32)
    }

    /// Offered airtime, deliberately uncapped to reveal over-subscription.
    pub fn duty_percent(self) -> Option<f64> {
        Some(self.airtime_ms()? * f64::from(self.transmissions_per_hour) / 36_000.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::SystemProfile;

    #[test]
    fn twenty_byte_packet_matches_published_airtimes_including_ldro() {
        // IET Communications, DOI 10.1049/iet-com.2019.0168, 125 kHz, CR 4/5.
        for (sf, ms) in (7..=12).zip([56.576, 102.912, 185.344, 370.688, 741.376, 1318.912]) {
            let packet = LoRaPhy {
                spreading_factor: sf,
                bandwidth_hz: 125000,
                payload_bytes: 20,
                preamble_symbols: 8,
                ..LoRaPhy::MESHTASTIC
            };
            assert!((packet.airtime_ms().unwrap() - ms).abs() < 1e-8);
        }
    }

    #[test]
    fn duty_uses_only_airtime_and_invalid_packets_are_unavailable() {
        let mut radio = LoRaPhy {
            extra_delay_ms: 82,
            transmissions_per_hour: 36000,
            ..LoRaPhy::MESHCORE
        };
        assert_eq!(radio.duty_percent(), radio.airtime_ms());
        assert!(radio.duty_percent().unwrap() > 100.);
        assert!(
            (f64::from(radio.latency_ms().unwrap()) - radio.airtime_ms().unwrap() - 82.).abs()
                < 0.001
        );
        radio.spreading_factor = 255;
        assert!(radio.airtime_ms().is_none());
    }

    #[test]
    fn legacy_system_omits_phy_and_bad_system_is_rejected() {
        let mut data = serde_json::to_value(SystemProfile::default()).unwrap();
        assert!(data.get("lora").is_none());
        assert_eq!(
            serde_json::from_value::<SystemProfile>(data.clone())
                .unwrap()
                .lora,
            None
        );
        data["lora"] = serde_json::to_value(LoRaPhy::MESHCORE).unwrap();
        assert_eq!(
            serde_json::from_value::<SystemProfile>(data.clone())
                .unwrap()
                .lora,
            Some(LoRaPhy::MESHCORE)
        );
        for (key, val) in [
            ("bandwidth_hz", 0),
            ("spreading_factor", 6),
            ("coding_denominator", 9),
            ("preamble_symbols", 2),
            ("payload_bytes", 0),
            ("hop_limit", 0),
            ("extra_delay_ms", 3600001),
        ] {
            let mut bad = data.clone();
            bad["lora"][key] = val.into();
            assert!(serde_json::from_value::<SystemProfile>(bad).is_err());
        }
    }
}
