//! Independent LoRa timing model. Pin each additional modem family separately.
use super::{EncodedFrame, SimError, profiles::RadioProfile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modem {
    /// SX1276 rules, including the synthetic v1 profile shared by both policies.
    Sx127x(RadioProfile),
}

pub fn time_on_air_us(frame: &EncodedFrame, modem: &Modem) -> Result<u64, SimError> {
    match modem {
        Modem::Sx127x(profile) => sx1276_us(frame.payload_bytes()?, profile),
    }
}

/// Semtech SX1276/77/78/79 rev. 7 (May 2020), pp. 14, 27–31, §4.1.1.7.
/// <https://cdn.sparkfun.com/assets/7/7/3/2/2/SX1276_Datasheet.pdf#page=31>
/// Use table 15 nominal bandwidths in Hz, without crystal or calibration corrections.
fn sx1276_us(bytes: u8, profile: &RadioProfile) -> Result<u64, SimError> {
    let sf = u64::from(profile.spreading_factor);
    let bw = u64::from(profile.bandwidth_hz);
    let rate = u64::from(profile.coding_rate_denominator);
    let band_supported = match profile.frequency_hz {
        137_000_000..=175_000_000 => bw <= 125_000,
        410_000_000..=525_000_000 | 862_000_000..=1_020_000_000 => true,
        _ => false,
    };
    if !band_supported
        || !matches!(
            bw,
            7_800
                | 10_400
                | 15_600
                | 20_800
                | 31_200
                | 41_700
                | 62_500
                | 125_000
                | 250_000
                | 500_000
        )
        || !(6..=12).contains(&sf)
        || (sf == 6 && profile.explicit_header)
        || !(5..=8).contains(&rate)
        || profile.preamble_symbols < 6
    {
        return Err(SimError::InvalidInput("Unsupported SX1276 modem settings"));
    }
    let chips = 1_u64 << sf;
    let de = u64::from(profile.low_data_rate_optimization);
    if chips * 1_000 > 16 * bw && de == 0 {
        return Err(SimError::InvalidInput(
            "Symbols over 16 ms require low data rate optimization",
        ));
    }

    // Clamp negative numerators before ceiling division. The denominator of
    // the configured code rate is already CR + 4 in the data sheet.
    let bits = 8 * u64::from(bytes) + 28 + 16 * u64::from(profile.crc);
    let overhead = 4 * sf + 20 * u64::from(!profile.explicit_header);
    let blocks = bits.saturating_sub(overhead).div_ceil(4 * (sf - 2 * de));
    let symbols = u64::from(profile.preamble_symbols) + 8 + blocks * rate;
    // Keep the 4.25-symbol addition exact. Even at the bounds there are
    // fewer than 6,000 quarter symbols. Round once to the nearest µs.
    let quarters = 4 * symbols + 17;
    Ok((quarters * chips * 250_000 + bw / 2) / bw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::profiles::RADIO;

    fn duration(app_bytes: u16, profile: RadioProfile) -> Result<u64, SimError> {
        let frame = EncodedFrame {
            app_bytes,
            ..Default::default()
        };
        time_on_air_us(&frame, &Modem::Sx127x(profile))
    }

    #[test]
    fn simulation_airtime_vectors() {
        // SX1276 §4.1.1.7. 176/28 rounds up to seven blocks.
        // 8 + 4.25 + 8 + 7 × 5 = 55.25 symbols of 1024 μs.
        let duration_us = duration(20, RADIO).unwrap();
        assert_eq!(duration_us, 56_576);
        for (bytes, us) in [(19, 51_456), (22, 56_576), (23, 61_696)] {
            assert_eq!(duration(bytes, RADIO), Ok(us));
        }
        // 164/40 rounds up to five blocks with DE, for 45.25 symbols.
        assert_eq!(
            duration(
                21,
                RadioProfile {
                    spreading_factor: 12,
                    low_data_rate_optimization: true,
                    ..RADIO
                }
            ),
            Ok(1_482_752)
        );
        // Implicit, no CRC. Negative numerator leaves only the fixed symbols.
        let short = RadioProfile {
            spreading_factor: 6,
            explicit_header: false,
            crc: false,
            preamble_symbols: 6,
            bandwidth_hz: 500_000,
            ..RADIO
        };
        assert_eq!(duration(1, short), Ok(2_336));
        // Two 4/8 blocks and 20.25 fixed symbols.
        assert_eq!(
            duration(
                8,
                RadioProfile {
                    spreading_factor: 8,
                    coding_rate_denominator: 8,
                    preamble_symbols: 8,
                    bandwidth_hz: 250_000,
                    ..short
                }
            ),
            Ok(37_120)
        );
        // Nominal bandwidths yield 169592.326 and 226666.667 μs.
        for (bandwidth_hz, us) in [(41_700, 169_592), (31_200, 226_667)] {
            assert_eq!(
                duration(
                    20,
                    RadioProfile {
                        bandwidth_hz,
                        ..RADIO
                    }
                ),
                Ok(us)
            );
        }
    }

    #[test]
    fn simulation_airtime_sf7_payload_codeword_boundaries() {
        // At SF7 with CRC, the first seven byte lengths occupy these many
        // codewords. Every additional seven bytes consumes two codewords.
        let first_codewords = [1, 2, 2, 2, 2, 3, 3];
        for bytes in 1..=255 {
            let index = bytes - 1;
            let codewords = first_codewords[usize::from(index % 7)] + 2 * u64::from(index / 7);
            for rate in 5..=8 {
                for (bandwidth_hz, symbol_us) in [
                    (62_500, 2_048),
                    (125_000, 1_024),
                    (250_000, 512),
                    (500_000, 256),
                ] {
                    let expected = (20 + codewords * u64::from(rate)) * symbol_us + symbol_us / 4;
                    let profile = RadioProfile {
                        coding_rate_denominator: rate,
                        bandwidth_hz,
                        ..RADIO
                    };
                    assert_eq!(
                        duration(bytes, profile),
                        Ok(expected),
                        "{bytes} bytes, {profile:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn simulation_airtime_rejects_unsupported_settings() {
        for bytes in [0, 256, u16::MAX] {
            assert!(duration(bytes, RADIO).is_err());
        }
        for profile in [
            RadioProfile {
                spreading_factor: 5,
                ..RADIO
            },
            RadioProfile {
                spreading_factor: 6,
                ..RADIO
            },
            RadioProfile {
                spreading_factor: 11,
                ..RADIO
            }, // Ts > 16 ms needs DE
            RadioProfile {
                spreading_factor: 13,
                ..RADIO
            },
            RadioProfile {
                coding_rate_denominator: 4,
                ..RADIO
            },
            RadioProfile {
                coding_rate_denominator: 9,
                ..RADIO
            },
            RadioProfile {
                bandwidth_hz: 0,
                ..RADIO
            },
            RadioProfile {
                bandwidth_hz: 123_456,
                ..RADIO
            },
            RadioProfile {
                bandwidth_hz: 250_000,
                frequency_hz: 169_000_000,
                ..RADIO
            },
            RadioProfile {
                frequency_hz: 0,
                ..RADIO
            },
            RadioProfile {
                preamble_symbols: 5,
                ..RADIO
            },
        ] {
            assert!(duration(20, profile).is_err(), "{profile:?}");
        }
    }
}
