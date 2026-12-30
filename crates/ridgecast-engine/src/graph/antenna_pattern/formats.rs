//! Bounded, worker-only readers for single-pattern, two-plane antenna files.
use super::*;

mod adf;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternFormat {
    Csv,
    Planet,
    RadioMobile,
    Adf,
}

pub fn import_pattern(
    path: &std::path::Path,
    cancel: &AtomicBool,
) -> Result<MeasuredAntennaPattern, String> {
    let format = match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "csv" => PatternFormat::Csv,
        "msi" | "pln" => PatternFormat::Planet,
        "ant" => PatternFormat::RadioMobile,
        "adf" => PatternFormat::Adf,
        _ => return Err("Choose a CSV, MSI, PLN, ANT or ADF pattern.".into()),
    };
    read(path, format, cancel)
}

pub(super) fn read(
    path: &std::path::Path,
    format: PatternFormat,
    cancel: &AtomicBool,
) -> Result<MeasuredAntennaPattern, String> {
    check(cancel)?;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut reader = file.take((MAX_PATTERN_BYTES + 1) as u64);
    let mut buffer = [0; 16384];
    loop {
        check(cancel)?;
        let read = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("Imported pattern");
    parse_pattern(&bytes, name, format, cancel)
}

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Antenna import cancelled".into())
    } else {
        Ok(())
    }
}

pub fn parse_pattern(
    bytes: &[u8],
    name: &str,
    format: PatternFormat,
    cancel: &AtomicBool,
) -> Result<MeasuredAntennaPattern, String> {
    check(cancel)?;
    if bytes.len() > MAX_PATTERN_BYTES {
        return Err("Antenna file exceeds 1 MiB.".into());
    }
    if format == PatternFormat::Csv {
        return parse_pattern_csv(bytes, name, cancel);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "Use an ASCII or UTF-8 pattern file.")?
        .trim_start_matches('\u{feff}');
    if text.contains('\0') {
        return Err("Binary antenna files are unsupported.".into());
    }
    let mut pattern = MeasuredAntennaPattern {
        name: name.to_owned(),
        azimuth: Vec::new(),
        elevation: Vec::new(),
    };
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'));
    match format {
        PatternFormat::RadioMobile => radio_mobile(&mut pattern, lines, cancel)?,
        PatternFormat::Planet => planet(&mut pattern, &mut lines, cancel)?,
        PatternFormat::Adf => adf::parse(&mut pattern, lines, cancel)?,
        PatternFormat::Csv => return Err("Expected a text cut format.".into()),
    }
    normalize(pattern)
}

fn number(value: &str) -> Result<f64, String> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| "Expected a finite number in the antenna cut.".into())
}

fn count(value: &str) -> Result<usize, String> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (2..=MAX_CUT_SAMPLES).contains(n))
        .ok_or_else(|| format!("Expected 2 to {MAX_CUT_SAMPLES} samples per cut."))
}

fn signed_angle(angle: f64) -> f64 {
    if angle > 180. {
        angle - 360.
    } else if angle < -180. {
        angle + 360.
    } else {
        angle
    }
}

fn radio_mobile<'a>(
    pattern: &mut MeasuredAntennaPattern,
    lines: impl Iterator<Item = &'a str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    // One dB value per degree. The vertical sweep starts overhead, reaches the
    // horizon at index 90 and continues down, then behind for a full V3 sweep.
    let mut rows = 0;
    for line in lines {
        check(cancel)?;
        let gain = number(line)?;
        if rows >= 720 || !(-300.0..=0.).contains(&gain) {
            return Err("Radio Mobile expects up to 720 relative gains in −300 to 0 dB.".into());
        }
        let (samples, angle_deg) = if rows < 360 {
            (&mut pattern.azimuth, rows as f64)
        } else {
            (&mut pattern.elevation, signed_angle(450. - rows as f64))
        };
        samples.push(PatternSample {
            angle_deg,
            relative_gain_db: gain,
        });
        rows += 1;
    }
    if !matches!(rows, 540 | 541 | 720) {
        return Err(
            "Radio Mobile requires 360 azimuth values and 180, 181 or 360 elevation values.".into(),
        );
    }
    Ok(())
}

fn planet<'a>(
    pattern: &mut MeasuredAntennaPattern,
    lines: &mut impl Iterator<Item = &'a str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    while let Some(line) = lines.next() {
        check(cancel)?;
        let (field, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let horizontal = field.eq_ignore_ascii_case("HORIZONTAL");
        if !horizontal && !field.eq_ignore_ascii_case("VERTICAL") {
            if field.eq_ignore_ascii_case("NAME") && !rest.trim().is_empty() {
                pattern.name = rest.trim().to_string();
            } else if !field.starts_with(|ch: char| ch.is_ascii_alphabetic())
                || !pattern.azimuth.is_empty()
                || !pattern.elevation.is_empty()
            {
                return Err("Unexpected row outside a Planet antenna cut.".into());
            }
            continue;
        }
        let samples = if horizontal {
            &mut pattern.azimuth
        } else {
            &mut pattern.elevation
        };
        if !samples.is_empty() {
            return Err("Duplicate Planet antenna cut.".into());
        }
        let size = count(rest)?;
        for _ in 0..size {
            check(cancel)?;
            let mut fields = lines
                .next()
                .ok_or("Truncated Planet antenna cut.")?
                .split_whitespace();
            let angle = number(fields.next().ok_or("Missing angle.")?)?;
            let attenuation = number(fields.next().ok_or("Missing attenuation.")?)?;
            if fields.next().is_some()
                || !(0.0..360.).contains(&angle)
                || !(0.0..=300.).contains(&attenuation)
            {
                return Err("Expected a Planet angle in [0, 360) and a nonnegative attenuation up to 300 dB.".into());
            }
            // Planet measures clockwise from the horizon in the vertical plane.
            let angle_deg = if horizontal {
                angle
            } else {
                signed_angle(-angle)
            };
            samples.push(PatternSample {
                angle_deg,
                relative_gain_db: -attenuation,
            });
        }
    }
    if pattern.elevation.is_empty() {
        return Err("Missing Planet VERTICAL cut.".into());
    }
    Ok(())
}
