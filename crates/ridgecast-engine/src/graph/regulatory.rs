//! Planning screens for peak link-budget power. Rule references and
//! alternatives omitted from each screen are in docs/reference/radio-checks.md.
use super::models::ResolvedNodeProfile;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Region {
    #[default]
    None,
    Us,
    Eu,
}

impl Region {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Us => "US",
            Self::Eu => "EU",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Service {
    #[default]
    Digital,
    Hopping25,
    Hopping50,
    Frs,
    Gmrs,
    GmrsFixed,
    Amateur,
}

impl Service {
    pub const ALL: [Self; 7] = [
        Self::Digital,
        Self::Hopping25,
        Self::Hopping50,
        Self::Frs,
        Self::Gmrs,
        Self::GmrsFixed,
        Self::Amateur,
    ];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Digital => "Part 15.247 digital",
            Self::Hopping25 => "Part 15.247 hopping (25–49)",
            Self::Hopping50 => "Part 15.247 hopping (50+)",
            Self::Frs => "FRS",
            Self::Gmrs => "GMRS mobile / portable",
            Self::GmrsFixed => "GMRS fixed",
            Self::Amateur => "Part 97 amateur",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Screen {
    pub region: Region,
    pub service: Service,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EuBand {
    pub low_mhz: f64,
    pub high_mhz: f64,
    pub erp_mw: f64,
    pub duty_percent: f64,
}

impl EuBand {
    const fn new(low_mhz: f64, high_mhz: f64, erp_mw: f64, duty_percent: f64) -> Self {
        Self {
            low_mhz,
            high_mhz,
            erp_mw,
            duty_percent,
        }
    }
}

/// Decision (EU) 2025/105, non-specific SRD duty-cycle alternatives.
/// 56b is the 25 mW option. 56a allows 5 mW without this duty-cycle screen.
pub const EU_BANDS: [EuBand; 6] = [
    EuBand::new(863., 865., 25., 0.1),
    EuBand::new(865., 868., 25., 1.),
    EuBand::new(868., 868.6, 25., 1.),
    EuBand::new(868.7, 869.2, 25., 0.1),
    EuBand::new(869.4, 869.65, 500., 10.),
    EuBand::new(869.7, 870., 25., 1.),
];

#[derive(Debug, Clone)]
pub struct Advisory {
    pub warning: bool,
    pub message: String,
    pub duty_limit_percent: Option<f64>,
}

fn message(warning: bool, text: impl Into<String>) -> Advisory {
    Advisory {
        warning,
        message: text.into(),
        duty_limit_percent: None,
    }
}

fn limit(value: f64, limit_mw: f64, quantity: &str, context: &str) -> Advisory {
    let cap = 10. * limit_mw.log10();
    let over = value > cap + 1e-9;
    let status = if over { "exceeds" } else { "within" };
    message(
        over,
        format!("{quantity} {value:.2} dBm {status} {limit_mw} mW ({cap:.2} dBm). {context}"),
    )
}

fn eu(frequency: f64, half_width: f64, erp: f64, duty: Option<f64>) -> Advisory {
    let Some(band) = EU_BANDS.iter().find(|b| {
        frequency >= b.low_mhz
            && frequency < b.high_mhz
            && frequency - half_width >= b.low_mhz - 1e-9
            && frequency + half_width <= b.high_mhz + 1e-9
    }) else {
        return message(
            true,
            "Outside the listed EU sub-bands or bandwidth crosses a boundary. Check national rules.",
        );
    };
    if band.low_mhz == 869.7 && erp <= 10. * 5f64.log10() + 1e-9 {
        return limit(erp, 5., "ERP", "869.7–870 MHz option 56a. No duty screen.");
    }
    let mut result = limit(
        erp,
        band.erp_mw,
        "ERP",
        &format!("{}–{} MHz.", band.low_mhz, band.high_mhz),
    );
    result.duty_limit_percent = Some(band.duty_percent);
    let status = if let Some(duty) = duty {
        if duty > band.duty_percent {
            result.warning = true;
            "exceeds"
        } else {
            "within"
        }
    } else {
        "unknown, compare with"
    };
    result
        .message
        .push_str(&format!(" Duty {status} {}%.", band.duty_percent));
    result
}

// Compare actual channel centers to 1 Hz tolerance. A frequency between
// channels must never silently inherit the nearest channel's power limit.
fn on_channel(mhz: f64, base: f64, count: u8) -> bool {
    (0..count).any(|i| (mhz - (base + 0.025 * f64::from(i))).abs() <= 0.000001)
}

fn personal(service: Service, mhz: f64, tx: f64, erp: f64) -> Advisory {
    let frs = service == Service::Frs;
    let fixed = service == Service::GmrsFixed;
    if on_channel(mhz, 462.55, 8) || (!frs && on_channel(mhz, 467.55, 8)) {
        if frs {
            return limit(erp, 2000., "ERP", "FRS channels 15–22.");
        }
        return limit(
            tx,
            if fixed { 15000. } else { 50000. },
            "TX",
            "GMRS main channel. Check station class and repeater restrictions.",
        );
    }
    if !fixed && on_channel(mhz, 462.5625, 7) {
        return limit(
            erp,
            if frs { 2000. } else { 5000. },
            "ERP",
            "462 MHz interstitial. Check station class.",
        );
    }
    if !fixed && on_channel(mhz, 467.5625, 7) {
        return limit(
            erp,
            500.,
            "ERP",
            "467 MHz interstitial. GMRS handheld only.",
        );
    }
    message(
        true,
        "No listed channel for this service and station class.",
    )
}

impl Screen {
    pub fn evaluate(
        self,
        radio: &ResolvedNodeProfile,
        mhz: f64,
        phy: Option<super::lora::LoRaPhy>,
    ) -> Advisory {
        let tx = radio.tx_power_dbm;
        let erp = radio.erp_dbm();
        if !mhz.is_finite()
            || mhz <= 0.
            || !erp.is_finite()
            || !tx.is_finite()
            || radio.system_loss_db < 0.
        {
            return message(true, "Check frequency, power, gain and feed loss inputs.");
        }
        if self.region == Region::None {
            return message(false, "Regional screen off.");
        }
        let half_width = phy.map_or(0., |p| f64::from(p.bandwidth_hz) / 2e6);
        if self.region == Region::Eu {
            return eu(mhz, half_width, erp, phy.and_then(|p| p.duty_percent()));
        }
        match self.service {
            Service::Amateur => message(
                false,
                "Part 97 information only. Use minimum necessary power. Check license, band privileges and peak envelope power limits.",
            ),
            Service::Gmrs | Service::GmrsFixed | Service::Frs => {
                personal(self.service, mhz, tx, erp)
            }
            service => {
                if mhz - half_width < 902. || mhz + half_width > 928. {
                    return message(true, "Outside the 902–928 MHz Part 15.247 screen.");
                }
                // 47 CFR 15.247(b)(4). Conservatively count full antenna gain
                // without crediting feed loss against the conducted power limit.
                let mw = if service == Service::Hopping25 {
                    250f64
                } else {
                    1000.
                };
                let maximum = 10. * mw.log10() - (radio.antenna_gain_dbi - 6.).max(0.);
                let over = tx > maximum + 1e-9;
                let status = if over { "exceeds" } else { "within" };
                let mut result = message(
                    over,
                    format!("TX {tx:.2} dBm {status} {maximum:.2} dBm after gain adjustment."),
                );
                if service == Service::Digital {
                    result.warning |= phy.is_some_and(|p| p.bandwidth_hz < 500_000);
                    result
                        .message
                        .push_str(" Verify measured 6 dB bandwidth ≥500 kHz and spectral density.");
                } else {
                    result
                        .message
                        .push_str(" Verify channel count, dwell, spacing and 20 dB bandwidth.");
                }
                result
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{
        lora::LoRaPhy,
        models::{NodeProfile, SystemProfile},
    };

    fn site(tx: f64) -> ResolvedNodeProfile {
        NodeProfile {
            tx_power_dbm: Some(tx),
            ..Default::default()
        }
        .resolve(Some(&SystemProfile {
            antenna_gain_dbi: 2.15,
            system_loss_db: 0.,
            ..Default::default()
        }))
    }

    #[test]
    fn eu_checks_the_full_channel_duty_and_low_power_alternative() {
        let screen = Screen {
            region: Region::Eu,
            ..Default::default()
        };
        let mut phy = LoRaPhy {
            transmissions_per_hour: 200,
            ..LoRaPhy::MESHTASTIC
        };
        let load = phy.duty_percent().unwrap();
        assert!((1.0..10.).contains(&load));
        for (mhz, limit) in [
            (864., 0.1),
            (867., 1.),
            (868.3, 1.),
            (869., 0.1),
            (869.525, 10.),
            (869.85, 1.),
        ] {
            let result = screen.evaluate(&site(13.), mhz, Some(phy));
            assert_eq!(result.duty_limit_percent, Some(limit));
            assert_eq!(result.warning, load > limit);
        }
        assert!(screen.evaluate(&site(1.), 869.6, Some(phy)).warning);
        assert!(screen.evaluate(&site(1.), 869.25, None).warning);
        phy.transmissions_per_hour = 1;
        assert!(screen.evaluate(&site(15.), 868.3, Some(phy)).warning);
        assert!(
            !screen
                .evaluate(
                    &site(6.),
                    869.85,
                    Some(LoRaPhy {
                        transmissions_per_hour: 999,
                        ..phy
                    })
                )
                .warning
        );
    }

    #[test]
    fn part_15_distinguishes_conducted_power_gain_and_channel_count() {
        let mut radio = site(30.);
        let mut screen = Screen {
            region: Region::Us,
            service: Service::Hopping50,
        };
        assert!(!screen.evaluate(&radio, 915., None).warning);
        screen.service = Service::Hopping25;
        assert!(screen.evaluate(&radio, 915., None).warning);
        screen.service = Service::Digital;
        assert!(
            screen
                .evaluate(&radio, 915., Some(LoRaPhy::MESHCORE))
                .warning
        );
        radio.antenna_gain_dbi = 7.;
        radio.system_loss_db = 10.;
        assert!(screen.evaluate(&radio, 915., None).warning);
        radio.tx_power_dbm = 29.;
        assert!(!screen.evaluate(&radio, 915., None).warning);
        assert!(screen.evaluate(&radio, 928.1, None).warning);
        assert_eq!(site(30.).erp_dbm(), 30.);
    }

    #[test]
    fn gmrs_main_channel_limits_are_conducted_and_frs_uses_erp() {
        let flag = |service, mhz, tx| {
            Screen {
                region: Region::Us,
                service,
            }
            .evaluate(&site(tx), mhz, None)
            .warning
        };
        assert!(flag(Service::Frs, 467.5625, 27.));
        assert!(!flag(Service::Frs, 462.725, 33.));
        assert!(flag(Service::Frs, 462.725, 34.));
        assert!(flag(Service::Frs, 462.72, 20.));
        assert!(flag(Service::Frs, 467.55, 20.));
        assert!(!flag(Service::Gmrs, 467.55, 43.));
        assert!(flag(Service::GmrsFixed, 467.55, 43.));
        assert!(!flag(Service::Gmrs, 462.7125, 36.));
        assert!(flag(Service::Gmrs, 462.7125, 37.));
        assert!(flag(Service::GmrsFixed, 462.7125, 20.));
        assert!(!flag(Service::Amateur, 144., 55.));
    }
}
