//! NSMA WG16.99.050 ADF, limited to one frequency and one co-polar pair.
//! Multiple frequencies or polarizations require an explicit choice upstream.
use super::*;

const INVALID: &str = "Expected one NSMA ADF pattern with AZ/EL or H/V cuts and dB data.";

pub(super) fn parse<'a>(
    pattern: &mut MeasuredAntennaPattern,
    mut lines: impl Iterator<Item = &'a str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut units = None;
    let mut planes = None;
    let mut frequency = None;
    let mut counts = None;
    let mut cuts = 0;
    let mut end = false;
    let mut polarization = None;
    while let Some(line) = lines.next() {
        check(cancel)?;
        if end {
            return Err("Trailing data after ADF ENDFIL.".into());
        }
        let (field, value) = header(line)?;
        match field.as_str() {
            "MODNUM" if !value.is_empty() => pattern.name = value.to_owned(),
            "GUNITS" => {
                let unit = value
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase();
                if units.is_some() || !matches!(unit.as_str(), "DBI" | "DBD" | "DBR" | "DB") {
                    return Err(
                        "Unsupported or duplicate ADF gain units. Use dB magnitude data.".into(),
                    );
                }
                units = Some(unit);
            }
            "NOFREQ" if value != "1" => {
                return Err("Select a single frequency before importing this ADF.".into());
            }
            "PATFRE" => {
                if frequency.replace(number(value)?).is_some() || frequency.is_some_and(|v| v <= 0.)
                {
                    return Err(INVALID.into());
                }
            }
            "NUMCUT" => {
                let size = value.parse::<usize>().map_err(|_| INVALID)?;
                if !(1..=2).contains(&size) || counts.replace(size).is_some() {
                    return Err(INVALID.into());
                }
            }
            "PATCUT" => {
                let (azimuth, boresight) = match value.to_ascii_uppercase().as_str() {
                    "AZ" => (true, true),
                    "EL" => (false, true),
                    "H" => (true, false),
                    "V" => (false, false),
                    _ => return Err(INVALID.into()),
                };
                if planes
                    .replace(boresight)
                    .is_some_and(|old| old != boresight)
                {
                    return Err(INVALID.into());
                }
                let samples = if azimuth {
                    &mut pattern.azimuth
                } else {
                    &mut pattern.elevation
                };
                if !samples.is_empty() {
                    return Err("Duplicate ADF plane. Select just one polarization.".into());
                }
                let mut size = None;
                let mut range = None;
                let mut pol = None;
                let first = loop {
                    check(cancel)?;
                    let row = lines.next().ok_or("Missing ADF samples.")?;
                    if !row.contains(':') {
                        break row;
                    }
                    let (field, value) = header(row)?;
                    match field.as_str() {
                        "NUPOIN" if size.is_none() => size = Some(count(value)?),
                        "FSTLST" if range.is_none() => {
                            let (a, b) = value.split_once(',').ok_or(INVALID)?;
                            range = Some((number(a)?, number(b)?));
                        }
                        "POLARI" if pol.is_none() => {
                            let (a, b) = value.split_once('/').ok_or(INVALID)?;
                            if a.is_empty() || !a.eq_ignore_ascii_case(b) {
                                return Err("Choose co-polar ADF cuts.".into());
                            }
                            pol = Some(a.to_ascii_uppercase());
                        }
                        "XORIEN" | "YORIEN" | "ZORIEN" => {}
                        _ => return Err(INVALID.into()),
                    }
                };
                if cuts != 0 && polarization != pol {
                    return Err("Mismatched ADF cut polarizations.".into());
                }
                polarization = pol;
                let size = size.ok_or("Missing ADF NUPOIN sample count.")?;
                let mut last = f64::NEG_INFINITY;
                for index in 0..size {
                    check(cancel)?;
                    let row = if index == 0 {
                        first
                    } else {
                        lines.next().ok_or("Truncated ADF pattern.")?
                    };
                    let mut fields = row.split(',');
                    let angle = number(fields.next().ok_or(INVALID)?)?;
                    let gain = number(fields.next().ok_or(INVALID)?)?;
                    if let Some(phase) = fields.next().filter(|s| !s.trim().is_empty()) {
                        number(phase)?;
                    }
                    if fields.next().is_some()
                        || !(-180.0..=360.).contains(&angle)
                        || angle <= last
                        || !(-300.0..=100.).contains(&gain)
                        || range.is_some_and(|(a, b)| {
                            (index == 0 && a != angle) || (index + 1 == size && b != angle)
                        })
                    {
                        return Err("Invalid ADF sample, order or angular limits.".into());
                    }
                    last = angle;
                    let angle_deg = if azimuth {
                        angle.rem_euclid(360.)
                    } else {
                        signed_angle(angle)
                    };
                    samples.push(PatternSample {
                        angle_deg,
                        relative_gain_db: gain,
                    });
                }
                cuts += 1;
            }
            "ENDFIL" if value.eq_ignore_ascii_case("EOF") => end = true,
            _ if cuts == 0 && field.chars().all(|c| c.is_ascii_alphanumeric()) => {}
            _ => return Err(INVALID.into()),
        }
    }
    if !end || units.is_none() || counts != Some(cuts) || frequency.is_none() {
        return Err(INVALID.into());
    }
    Ok(())
}

fn header(line: &str) -> Result<(String, &str), String> {
    let (field, rest) = line.split_once(':').ok_or(INVALID)?;
    let value = rest.trim().strip_prefix(',').unwrap_or(rest.trim()).trim();
    Ok((field.trim().to_ascii_uppercase(), value))
}
