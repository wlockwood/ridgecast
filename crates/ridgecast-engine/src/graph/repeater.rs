//! Coordination metadata. RF modeling uses radio tuning or the network
//! frequency, independent of the directory or subscriber offset.
use serde::{Deserialize, Serialize};

pub mod chirp;

/// One access method per logical channel. CTCSS is stored in tenths of a Hz
/// and DCS in displayed digits (023 is stored as decimal 23).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    #[default]
    Open,
    Ctcss(u16),
    Dcs(u16),
    Dmr(u8),
    P25(u16),
}

impl Access {
    pub fn label(self) -> String {
        match self {
            Self::Open => "Open".into(),
            Self::Ctcss(t) => format!("CTCSS {:.1} Hz", f64::from(t) / 10.),
            Self::Dcs(code) => format!("DCS {code:03}"),
            Self::Dmr(code) => format!("DMR CC {code}"),
            Self::P25(nac) => format!("P25 NAC {nac:03X}"),
        }
    }

    /// Open analog squelch can hear either analog tone family.
    pub fn shared(self, other: Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (Self::Open, Self::Ctcss(_) | Self::Dcs(_))
                    | (Self::Ctcss(_) | Self::Dcs(_), Self::Open)
            )
    }
}

// Use integer Hz so equal channels compare exactly across CSV, JSON and UI edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Record")]
pub struct Repeater {
    pub output_hz: u64,
    pub input_hz: u64,
    pub access: Access,
}

#[derive(Deserialize)]
struct Record {
    output_hz: u64,
    input_hz: u64,
    #[serde(default)]
    access: Access,
}

impl TryFrom<Record> for Repeater {
    type Error = String;
    fn try_from(record: Record) -> Result<Self, String> {
        let repeater = Self {
            output_hz: record.output_hz,
            input_hz: record.input_hz,
            access: record.access,
        };
        repeater.validate()?;
        Ok(repeater)
    }
}

pub const MAX_HZ: u64 = 100_000_000_000;

impl Repeater {
    pub fn validate(self) -> Result<(), String> {
        if !(1..=MAX_HZ).contains(&self.output_hz) || !(1..=MAX_HZ).contains(&self.input_hz) {
            return Err("Repeater frequencies must be between 1 Hz and 100 GHz.".into());
        }
        let valid = match self.access {
            Access::Open => true,
            Access::Ctcss(t) => (501..=2999).contains(&t),
            Access::Dcs(t) => t <= 777 && t % 10 < 8 && (t / 10) % 10 < 8,
            Access::Dmr(t) => t <= 15,
            Access::P25(t) => t <= 0xFFF,
        };
        if valid {
            Ok(())
        } else {
            Err("Invalid CTCSS, DCS, DMR color code or P25 NAC.".into())
        }
    }

    pub fn output_mhz(self) -> f64 {
        self.output_hz as f64 / 1e6
    }
    pub fn input_mhz(self) -> f64 {
        self.input_hz as f64 / 1e6
    }

    pub fn from_columns(columns: &[(&str, &str)]) -> Result<Self, String> {
        let mut output = None;
        let mut input = None;
        let mut offset = None;
        let mut access = None;
        let bad = "Invalid repeater record. Check units, access code and duplicate columns.";
        let mhz = |text: &str| -> Result<i64, String> {
            let hz = text.parse::<f64>().map_err(|_| bad)? * 1e6;
            if !hz.is_finite() || hz.abs() > MAX_HZ as f64 || (hz.round() - hz).abs() > 0.0001 {
                return Err(bad.into());
            }
            Ok(hz.round() as i64)
        };
        for &(key, value) in columns {
            let text = value.trim();
            match key {
                "output_mhz" if output.is_none() => output = Some(mhz(text)?),
                "input_mhz" if input.is_none() => input = Some(mhz(text)?),
                "offset_mhz" if offset.is_none() => offset = Some(mhz(text)?),
                "ctcss" if access.is_none() => {
                    let tenths = text.parse::<f64>().map_err(|_| bad)? * 10.;
                    if !tenths.is_finite() || (tenths - tenths.round()).abs() > 1e-8 {
                        return Err(bad.into());
                    }
                    access = Some(Access::Ctcss(tenths.round() as u16));
                }
                "dcs" if access.is_none() && text.len() <= 3 => {
                    access = Some(Access::Dcs(text.parse().map_err(|_| bad)?))
                }
                "dmr_color" if access.is_none() => {
                    access = Some(Access::Dmr(text.parse().map_err(|_| bad)?))
                }
                "p25_nac" if access.is_none() => {
                    let digits = text
                        .strip_prefix("0x")
                        .or_else(|| text.strip_prefix("0X"))
                        .unwrap_or(text);
                    if digits.len() > 3 || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
                        return Err(bad.into());
                    }
                    access = Some(Access::P25(
                        u16::from_str_radix(digits, 16).map_err(|_| bad)?,
                    ));
                }
                _ => return Err(bad.into()),
            }
        }
        let output = output.ok_or("Specify output_mhz for every repeater.")?;
        if input.is_some() && offset.is_some() {
            return Err("Choose input_mhz or offset_mhz, not both.".into());
        }
        let input = input.unwrap_or(output + offset.unwrap_or(0));
        Record {
            output_hz: output.try_into().map_err(|_| bad)?,
            input_hz: input.try_into().map_err(|_| bad)?,
            access: access.unwrap_or_default(),
        }
        .try_into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_and_input_records_agree_and_invalid_values_cannot_roundtrip() {
        let a = Repeater::from_columns(&[
            ("dcs", "023"),
            ("output_mhz", "146.94"),
            ("offset_mhz", "-0.6"),
        ])
        .unwrap();
        let b = Repeater::from_columns(&[
            ("input_mhz", "146.34"),
            ("output_mhz", "146.940"),
            ("dcs", "23"),
        ])
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.input_hz, 146340000);
        let mut encoded = serde_json::to_value(a).unwrap();
        assert_eq!(
            serde_json::from_value::<Repeater>(encoded.clone()).unwrap(),
            a
        );
        encoded["access"]["Dcs"] = 888.into();
        assert!(serde_json::from_value::<Repeater>(encoded).is_err());
        for pair in [
            ("output_mhz", "-1"),
            ("input_mhz", "NaN"),
            ("input_mhz", "0"),
            ("offset_mhz", "-145"),
            ("dmr_color", "16"),
            ("p25_nac", "1000"),
            ("ctcss", "67.01"),
            ("dcs", "018"),
        ] {
            assert!(Repeater::from_columns(&[("output_mhz", "145"), pair]).is_err());
        }
        assert!(
            Repeater::from_columns(&[("output_mhz", "145"), ("ctcss", "85.4"), ("dcs", "023")])
                .is_err()
        );
    }
}
