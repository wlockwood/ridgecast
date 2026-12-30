//! Coordinate parsing for RidgeCast.
//!
//! Handles decimal degrees (DD), degrees-decimal-minutes (DMM), and
//! degrees-minutes-seconds (DMS) coordinate formats, with or without
//! hemisphere indicators (N/S/E/W).

/// A compass hemisphere letter; North/South apply to latitude, East/West to longitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hemisphere {
    North,
    South,
    East,
    West,
}

impl Hemisphere {
    pub fn from_char(c: char) -> Option<Self> {
        match c.to_ascii_uppercase() {
            'N' => Some(Self::North),
            'S' => Some(Self::South),
            'E' => Some(Self::East),
            'W' => Some(Self::West),
            _ => None,
        }
    }

    pub fn is_latitude(self) -> bool {
        matches!(self, Self::North | Self::South)
    }

    pub fn is_longitude(self) -> bool {
        matches!(self, Self::East | Self::West)
    }

    pub fn is_negative(self) -> bool {
        matches!(self, Self::South | Self::West)
    }
}

/// One parsed latitude or longitude: signed decimal degrees (South and West are negative) plus
/// the hemisphere the text named, if any. The hemisphere is what lets a pair be put in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParsedCoordinate {
    pub value: f64,
    pub hemisphere: Option<Hemisphere>,
}

/// Normalizes various Unicode primes, quotation marks, and ordinal indicators.
pub(crate) fn normalize_coordinate_string(s: &str) -> String {
    s.replace(['″', '”', '“'], "\"")
        .replace(['′', '’', '‘', 'ʹ'], "'")
        .replace(['º', '˚'], "°")
        .replace('−', "-")
        .replace("''", "\"")
}

/// Extracts all numeric values (integers or floating-point decimals) from the text.
///
/// Errors on a sign that does not start a number (outside a hyphenated word), so a stray sign is
/// never silently dropped by the decimal-pair fallback.
fn extract_numbers(text: &str) -> Result<Vec<f64>, &'static str> {
    let mut numbers = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        let is_sign = b == b'+' || b == b'-';
        let is_start = if is_sign {
            if i + 1 < len {
                let next = bytes[i + 1];
                next.is_ascii_digit()
                    || (next == b'.' && i + 2 < len && bytes[i + 2].is_ascii_digit())
            } else {
                false
            }
        } else if b.is_ascii_digit() {
            true
        } else if b == b'.' {
            i + 1 < len && bytes[i + 1].is_ascii_digit()
        } else {
            false
        };

        if is_sign && !is_start {
            // A hyphen inside a prose word is harmless; a stray numeric sign
            // must not disappear when falling back to decimal extraction.
            let inside_word = i > 0
                && bytes[i - 1].is_ascii_alphabetic()
                && bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic);
            if !inside_word {
                return Err("Invalid sign in coordinate");
            }
        }
        if is_start {
            let start = i;
            if is_sign {
                i += 1;
            }
            let mut dot_count = 0;
            while i < len {
                if bytes[i].is_ascii_digit() {
                    i += 1;
                } else if bytes[i] == b'.' {
                    dot_count += 1;
                    i += 1;
                } else {
                    break;
                }
            }
            let mut slice = &text[start..i];
            if dot_count > 1 && slice.ends_with('.') && !slice.ends_with("..") {
                slice = &slice[..slice.len() - 1];
            }
            let val = slice
                .parse::<f64>()
                .map_err(|_| "Invalid numeric value in coordinate")?;
            if !val.is_finite() {
                return Err("Coordinates must be finite numbers");
            }
            numbers.push(val);
        } else {
            i += 1;
        }
    }

    Ok(numbers)
}

/// Parses a single coordinate string (latitude or longitude).
///
/// Supports:
/// - Decimal degrees: `45.8383`, `-120.333`
/// - DMS markup: `45°57'10.00"N`, `123°56'18.73"W`, `45°57'10.00"`, `-123°56'18.73"`
/// - DMM markup: `45°57.1667'N`, `123°56.3122'W`
/// - Variants: `45d 57m 10s`, `45:57:10`, `45° 57' 10.00" N`
///
/// Returns signed degrees; the hemisphere may lead or trail, and a sign that contradicts it is an
/// error. Only minutes and seconds are range-checked; latitude/longitude limits are enforced when
/// a pair is resolved.
pub(crate) fn parse_single_coordinate(raw: &str) -> Result<ParsedCoordinate, &'static str> {
    let norm = normalize_coordinate_string(raw);
    let mut s = norm.trim();

    while (s.starts_with('(') && s.ends_with(')'))
        || (s.starts_with('[') && s.ends_with(']'))
        || (s.starts_with('{') && s.ends_with('}'))
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.starts_with('\'')
        && s.ends_with('\'')
        && s.len() >= 2
        && !s[1..s.len() - 1].contains('\'')
        && !s.contains('°')
    {
        s = s[1..s.len() - 1].trim();
    }
    s = s.trim_end_matches([',', ';']);

    if s.is_empty() {
        return Err("Coordinate string is empty");
    }

    let mut hemisphere = None;
    let s_lower = s.to_ascii_lowercase();
    if s_lower.starts_with("north") {
        hemisphere = Some(Hemisphere::North);
        s = s["north".len()..].trim();
    } else if s_lower.starts_with("south") {
        hemisphere = Some(Hemisphere::South);
        s = s["south".len()..].trim();
    } else if s_lower.starts_with("east") {
        hemisphere = Some(Hemisphere::East);
        s = s["east".len()..].trim();
    } else if s_lower.starts_with("west") {
        hemisphere = Some(Hemisphere::West);
        s = s["west".len()..].trim();
    } else if let Some(first_char) = s.chars().next()
        && let Some(h) = Hemisphere::from_char(first_char)
    {
        let rest = &s[first_char.len_utf8()..];
        if rest.starts_with(|c: char| {
            c.is_whitespace() || c == '+' || c == '-' || c == '.' || c.is_ascii_digit()
        }) {
            hemisphere = Some(h);
            s = rest.trim();
        }
    }

    if hemisphere.is_none() {
        let s_lower = s.to_ascii_lowercase();
        if s_lower.ends_with("north") {
            hemisphere = Some(Hemisphere::North);
            s = s[..s.len() - "north".len()].trim();
        } else if s_lower.ends_with("south") {
            hemisphere = Some(Hemisphere::South);
            s = s[..s.len() - "south".len()].trim();
        } else if s_lower.ends_with("east") {
            hemisphere = Some(Hemisphere::East);
            s = s[..s.len() - "east".len()].trim();
        } else if s_lower.ends_with("west") {
            hemisphere = Some(Hemisphere::West);
            s = s[..s.len() - "west".len()].trim();
        } else if let Some(last_char) = s.chars().last()
            && let Some(h) = Hemisphere::from_char(last_char)
        {
            let before = &s[..s.len() - last_char.len_utf8()];
            // Uppercase S always means South. Lowercase s after three
            // angular components is the conventional seconds unit.
            let is_seconds = last_char == 's'
                && before.trim_end().ends_with(|c: char| c.is_ascii_digit())
                && before.contains(['°', 'd', 'D', '\'', 'm', 'M', ':'])
                && extract_numbers(before).is_ok_and(|numbers| numbers.len() == 3);
            if !is_seconds {
                hemisphere = Some(h);
                s = before.trim();
            }
        }
    }

    let mut sign = None;
    if let Some(rest) = s.strip_prefix('-') {
        sign = Some(true);
        s = rest.trim();
    } else if let Some(rest) = s.strip_prefix('+') {
        sign = Some(false);
        s = rest.trim();
    }

    if let (Some(negative), Some(h)) = (sign, hemisphere)
        && negative != h.is_negative()
    {
        return Err("Coordinate sign conflicts with its hemisphere indicator");
    }

    // Match the entire coordinate, including units in their expected order.
    // Extracting just the numbers would silently discard typos and directions.
    static COMPONENTS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let components = COMPONENTS.get_or_init(|| {
        regex::Regex::new(concat!(
            r#"(?xi) ^ ([0-9]+(?:\.[0-9]*)?|\.[0-9]+)"#,
            r#"(?: (?:\s*[°d:]\s*|\s+) ([0-9]+(?:\.[0-9]*)?|\.[0-9]+)"#,
            r#"(?: (?:\s*['m:]\s*|\s+) ([0-9]+(?:\.[0-9]*)?|\.[0-9]+) \s*(?-i:["s])?"#,
            r#"| \s*['m]?) | \s*[°d]?) $"#,
        ))
        .expect("coordinate component regex is valid")
    });
    let captures = components.captures(s).ok_or(
        "Invalid coordinate. Use decimal degrees, degrees/minutes, or degrees/minutes/seconds",
    )?;
    let numbers = extract_numbers(s)?;
    let has_dms_markup = s.contains(['°', '\'', '"', ':', 'd', 'D', 'm', 'M', 's', 'S']);
    if numbers.len() > 1 && !has_dms_markup && hemisphere.is_none() {
        return Err("Ambiguous numeric sequence without coordinate symbols");
    }
    for index in 1..numbers.len() {
        if captures[index].contains('.') {
            return Err("Only the last coordinate component may have a decimal fraction");
        }
    }

    let (deg, min, sec) = match numbers.len() {
        1 => (numbers[0], 0.0, 0.0),
        2 => (numbers[0], numbers[1], 0.0),
        3 => (numbers[0], numbers[1], numbers[2]),
        _ => return Err("Too many numeric values in coordinate"),
    };

    if !(0.0..60.0).contains(&min) {
        return Err("Minutes must be between 0 and 59.999...");
    }
    if !(0.0..60.0).contains(&sec) {
        return Err("Seconds must be between 0 and 59.999...");
    }
    if deg < 0.0 {
        return Err(
            "Negative degree values in DMS format must use leading minus or hemisphere indicator",
        );
    }

    let abs_val = deg + (min / 60.0) + (sec / 3600.0);
    let final_val = if sign == Some(true) || hemisphere.is_some_and(|h| h.is_negative()) {
        -abs_val
    } else {
        abs_val
    };

    Ok(ParsedCoordinate {
        value: final_val,
        hemisphere,
    })
}

/// Orders two parsed coordinates as `(lat, lon)` using their hemispheres (swapping if the first
/// is a longitude or the second a latitude) and range-checks the result. Unlabelled input is
/// taken as latitude first.
fn resolve_pair(c1: ParsedCoordinate, c2: ParsedCoordinate) -> Result<(f64, f64), &'static str> {
    if let (Some(h1), Some(h2)) = (c1.hemisphere, c2.hemisphere)
        && h1.is_latitude() == h2.is_latitude()
    {
        return Err("Provide one latitude (N/S) and one longitude (E/W)");
    }
    let (lat, lon) = if pair_is_reversed(c1, c2) {
        (c2.value, c1.value)
    } else {
        (c1.value, c2.value)
    };

    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        return Err(
            "Coordinates are out of range. Latitude must be -90 to 90 and longitude must be -180 to 180",
        );
    }

    Ok((lat, lon))
}

fn pair_is_reversed(c1: ParsedCoordinate, c2: ParsedCoordinate) -> bool {
    c1.hemisphere.is_some_and(Hemisphere::is_longitude)
        || c2.hemisphere.is_some_and(Hemisphere::is_latitude)
}

/// Attempts to split a combined coordinate text into two candidate coordinate strings.
///
/// Returns them as `(latitude, longitude)` text, swapped if hemispheres show they were given the
/// other way round. Tries explicit delimiters first, then whitespace, then the position just
/// after a hemisphere letter or closing seconds quote. `None` if no split parses as a valid pair.
pub(crate) fn split_coordinate_pair(text: &str) -> Option<(String, String)> {
    let norm = normalize_coordinate_string(text);
    let mut s = norm.trim();
    while (s.starts_with('(') && s.ends_with(')'))
        || (s.starts_with('[') && s.ends_with(']'))
        || (s.starts_with('{') && s.ends_with('}'))
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return None;
    }

    for delim in [',', ';', '/', '\n'] {
        if s.contains(delim) {
            let parts: Vec<&str> = s.split(delim).collect();
            if parts.len() == 2 {
                let p0 = parts[0].trim();
                let p1 = parts[1].trim();
                if let (Ok(c1), Ok(c2)) = (parse_single_coordinate(p0), parse_single_coordinate(p1))
                    && resolve_pair(c1, c2).is_ok()
                {
                    return if pair_is_reversed(c1, c2) {
                        Some((p1.to_string(), p0.to_string()))
                    } else {
                        Some((p0.to_string(), p1.to_string()))
                    };
                }
            }
        }
    }

    let char_indices: Vec<(usize, char)> = s.char_indices().collect();
    for (i, &(byte_idx, ch)) in char_indices.iter().enumerate() {
        if ch.is_whitespace() && byte_idx > 0 && byte_idx < s.len() {
            let left = s[..byte_idx].trim();
            let right = s[byte_idx..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && let (Ok(c1), Ok(c2)) = (
                    parse_single_coordinate(left),
                    parse_single_coordinate(right),
                )
                && resolve_pair(c1, c2).is_ok()
            {
                return if pair_is_reversed(c1, c2) {
                    Some((right.to_string(), left.to_string()))
                } else {
                    Some((left.to_string(), right.to_string()))
                };
            }
        } else if (Hemisphere::from_char(ch).is_some() || ch == '"') && i + 1 < char_indices.len() {
            let next_idx = char_indices[i + 1].0;
            let left = s[..next_idx].trim();
            let right = s[next_idx..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && let (Ok(c1), Ok(c2)) = (
                    parse_single_coordinate(left),
                    parse_single_coordinate(right),
                )
                // An unseparated E followed by a bare number can be an
                // exponent (1e2), not a complete longitude/latitude pair.
                && !(matches!(ch, 'e' | 'E')
                    && !s[next_idx..].starts_with(char::is_whitespace)
                    && c2.hemisphere.is_none())
                && resolve_pair(c1, c2).is_ok()
            {
                return if pair_is_reversed(c1, c2) {
                    Some((right.to_string(), left.to_string()))
                } else {
                    Some((left.to_string(), right.to_string()))
                };
            }
        }
    }

    None
}

/// Parses exactly two coordinates (latitude, longitude) from arbitrary text.
///
/// Supports:
/// - Decimal pairs: `45.8383, -120.333`, `45.8383 -120.333`, `{"lat": 45.8383, "lon": -120.333}`
/// - DMS pairs: `45°57'10.00"N 123°56'18.73"W`, `45°57'10.00" 123°56'18.73"`, `45°57'10.00", -123°56'18.73"`
/// - Degrees-decimal-minutes pairs: `45° 57.167' N, 123° 56.312' W`
///
/// Returns `(lat, lon)` in signed decimal degrees. Only plain decimal pairs get the loose
/// "pull two numbers out of the text" fallback; anything with units or direction words that fails
/// to parse is an error rather than a guess.
pub(crate) fn parse_coordinate_pair(text: &str) -> Result<(f64, f64), &'static str> {
    let norm = normalize_coordinate_string(text);
    let s = norm.trim();

    if let Some((left, right)) = split_coordinate_pair(s)
        && let (Ok(c1), Ok(c2)) = (
            parse_single_coordinate(&left),
            parse_single_coordinate(&right),
        )
    {
        return resolve_pair(c1, c2);
    }

    // Prose and JSON clipboard conveniences are for plain decimal pairs only.
    // Never recover a failed directional/angular coordinate by dropping its units.
    let has_coordinate_words = s.split(|c: char| !c.is_ascii_alphabetic()).any(|word| {
        (!word.is_empty() && word.chars().all(|c| Hemisphere::from_char(c).is_some()))
            || matches!(
                word.to_ascii_lowercase().as_str(),
                "n" | "s" | "e" | "w" | "north" | "south" | "east" | "west" | "d" | "m"
            )
    });
    let has_attached_letters = s.as_bytes().windows(2).any(|pair| {
        (pair[0].is_ascii_digit() && pair[1].is_ascii_alphabetic())
            || (pair[0].is_ascii_alphabetic() && pair[1].is_ascii_digit())
    });
    static QUOTED_DECIMAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let quoted_decimal = QUOTED_DECIMAL.get_or_init(|| {
        regex::Regex::new(concat!(
            r#""\s*([+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+))\s*""#,
            "|",
            r#"'\s*([+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+))\s*'"#,
        ))
        .expect("quoted decimal regex is valid")
    });
    let unquoted = quoted_decimal.replace_all(s, "$1$2");
    let mut previous = None;
    let has_angular_punctuation = unquoted.chars().filter(|c| !c.is_whitespace()).any(|c| {
        let is_unit =
            matches!(c, ':' | '\'' | '"') && previous.is_some_and(|p: char| p.is_ascii_digit());
        previous = Some(c);
        is_unit
    });
    if has_coordinate_words || has_attached_letters || s.contains('°') || has_angular_punctuation {
        return Err("Invalid coordinate pair. Check hemisphere indicators and coordinate units");
    }
    let numbers = extract_numbers(s)?;
    if numbers.len() == 2 {
        let lat = numbers[0];
        let lon = numbers[1];

        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return Err(
                "Coordinates are out of range. Latitude must be -90 to 90 and longitude must be -180 to 180",
            );
        }

        return Ok((lat, lon));
    }

    Err(
        "Clipboard must contain exactly two numeric coordinates (latitude and longitude). Format e.g. 45.8383, -120.333 or 45°57'10\"N 123°56'19\"W",
    )
}

/// Parses coordinates from the Add Node dialog inputs.
///
/// If `lon_str` is empty, attempts to parse a full coordinate pair from `lat_str`.
/// If both inputs are provided, parses each coordinate independently and detects
/// hemisphere direction.
pub(crate) fn parse_dialog_coordinates(lat_str: &str, lon_str: &str) -> Result<(f64, f64), String> {
    let lat_trimmed = lat_str.trim();
    let lon_trimmed = lon_str.trim();

    if lon_trimmed.is_empty() {
        return parse_coordinate_pair(lat_trimmed).map_err(str::to_string);
    }

    let c1 = parse_single_coordinate(lat_trimmed).map_err(str::to_string)?;
    let c2 = parse_single_coordinate(lon_trimmed).map_err(str::to_string)?;

    resolve_pair(c1, c2).map_err(str::to_string)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CoordinateWarnings {
    pub zero_latitude: bool,
    pub zero_longitude: bool,
    pub distant: bool,
}

pub(crate) fn coordinate_warnings(
    lat: f64,
    lon: f64,
    nodes: impl Iterator<Item = (f64, f64)>,
) -> CoordinateWarnings {
    let mut any = false;
    let mut nearby = false;
    for (node_lat, node_lon) in nodes {
        any = true;
        if crate::engine::terrain::haversine_distance_m(lat, lon, node_lat, node_lon) <= 500_000.0 {
            nearby = true;
            break;
        }
    }
    CoordinateWarnings {
        zero_latitude: lat == 0.0,
        zero_longitude: lon == 0.0,
        distant: any && !nearby,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_warnings_check_zero_and_nearest_existing_node() {
        assert_eq!(
            coordinate_warnings(0.0, 0.0, std::iter::empty()),
            CoordinateWarnings {
                zero_latitude: true,
                zero_longitude: true,
                distant: false,
            }
        );
        assert!(coordinate_warnings(45.0, -120.0, [(50.0, -120.0)].into_iter()).distant);
        assert!(
            !coordinate_warnings(45.0, -120.0, [(50.0, -120.0), (45.1, -120.0)].into_iter())
                .distant
        );
        assert!(!coordinate_warnings(45.0, -120.0, std::iter::empty()).distant);
        assert!(!coordinate_warnings(1.0, 1.0, [(5.49, 1.0)].into_iter()).distant);
        assert!(coordinate_warnings(1.0, 1.0, [(5.51, 1.0)].into_iter()).distant);
        assert_eq!(
            parse_dialog_coordinates("45.8383 N", "123°56'19\"W")
                .unwrap()
                .0,
            45.8383
        );
    }

    const fn expected_lat() -> f64 {
        45.0 + 57.0 / 60.0 + 10.0 / 3600.0
    }

    const fn expected_lon_west() -> f64 {
        -(123.0 + 56.0 / 60.0 + 18.73 / 3600.0)
    }

    const fn expected_lon_east() -> f64 {
        123.0 + 56.0 / 60.0 + 18.73 / 3600.0
    }

    #[test]
    fn parse_dms_with_hemisphere_indicators() {
        let (lat, lon) = parse_coordinate_pair("45°57'10.00\"N 123°56'18.73\"W").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dms_without_hemisphere_indicators() {
        let (lat, lon) = parse_coordinate_pair("45°57'10.00\" 123°56'18.73\"").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_east()).abs() < 1e-6);

        let (lat, lon) = parse_coordinate_pair("45°57'10.00\" -123°56'18.73\"").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dms_comma_separated() {
        let (lat, lon) = parse_coordinate_pair("45°57'10.00\"N, 123°56'18.73\"W").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);

        let (lat, lon) = parse_coordinate_pair("45°57'10.00\", -123°56'18.73\"").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dms_spaced_components() {
        let (lat, lon) = parse_coordinate_pair("45° 57' 10.00\" N 123° 56' 18.73\" W").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dms_unicode_quotes() {
        let (lat, lon) = parse_coordinate_pair("45°57′10.00″N 123°56′18.73″W").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_single_coordinates() {
        let lat = parse_single_coordinate("45°57'10.00\"N").unwrap();
        assert!((lat.value - expected_lat()).abs() < 1e-6);
        assert_eq!(lat.hemisphere, Some(Hemisphere::North));

        let lon = parse_single_coordinate("123°56'18.73\"W").unwrap();
        assert!((lon.value - expected_lon_west()).abs() < 1e-6);
        assert_eq!(lon.hemisphere, Some(Hemisphere::West));

        let unsigned_lat = parse_single_coordinate("45°57'10.00\"").unwrap();
        assert!((unsigned_lat.value - expected_lat()).abs() < 1e-6);
        assert_eq!(unsigned_lat.hemisphere, None);

        let signed_lon = parse_single_coordinate("-123°56'18.73\"").unwrap();
        assert!((signed_lon.value - expected_lon_west()).abs() < 1e-6);
        assert_eq!(signed_lon.hemisphere, None);
    }

    #[test]
    fn parse_dialog_coordinates_separate_fields() {
        let (lat, lon) = parse_dialog_coordinates("45°57'10.00\"N", "123°56'18.73\"W").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);

        let (lat, lon) = parse_dialog_coordinates("45°57'10.00\"", "-123°56'18.73\"").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dialog_coordinates_combined_in_latitude_field() {
        let (lat, lon) = parse_dialog_coordinates("45°57'10.00\"N 123°56'18.73\"W", "").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn parse_dialog_coordinates_swapped_with_indicators() {
        let (lat, lon) = parse_dialog_coordinates("123°56'18.73\"W", "45°57'10.00\"N").unwrap();
        assert!((lat - expected_lat()).abs() < 1e-6);
        assert!((lon - expected_lon_west()).abs() < 1e-6);
    }

    #[test]
    fn split_coordinate_pair_test() {
        let (lat, lon) = split_coordinate_pair("45°57'10.00\"N 123°56'18.73\"W").unwrap();
        assert_eq!(lat, "45°57'10.00\"N");
        assert_eq!(lon, "123°56'18.73\"W");

        let (lat, lon) = split_coordinate_pair("45°57'10.00\" 123°56'18.73\"").unwrap();
        assert_eq!(lat, "45°57'10.00\"");
        assert_eq!(lon, "123°56'18.73\"");

        assert!(split_coordinate_pair("45°57'10.00\"N").is_none());
    }

    #[test]
    fn decimal_hemispheres_preserve_direction() {
        for (input, expected) in [
            ("45S, 120E", (-45.0, 120.0)),
            ("45s 120w", (-45.0, -120.0)),
            ("S.5, W.25", (-0.5, -0.25)),
            ("120W 45S", (-45.0, -120.0)),
            ("45 south, 120 east", (-45.0, 120.0)),
        ] {
            assert_eq!(parse_coordinate_pair(input), Ok(expected), "{input}");
        }
        assert_eq!(parse_dialog_coordinates("45S", "120E"), Ok((-45.0, 120.0)));
    }

    #[test]
    fn seconds_suffix_is_distinct_from_south() {
        for input in ["45d30m30s", "45:30:30s", "45°30'30s"] {
            let parsed = parse_single_coordinate(input).unwrap();
            assert!((parsed.value - 45.50833333333333).abs() < 1e-10, "{input}");
            assert_eq!(parsed.hemisphere, None, "{input}");
        }
        assert_eq!(parse_single_coordinate("45°30S").unwrap().value, -45.5);
        assert!(
            (parse_single_coordinate("45°30'30S").unwrap().value + 45.50833333333333).abs() < 1e-10
        );
    }

    #[test]
    fn contradictory_directions_are_rejected() {
        for input in [
            "45N, 60N",
            "45E, 60W",
            "-45N, 120E",
            "+45S, 120E",
            "N45S, 120E",
        ] {
            assert!(parse_coordinate_pair(input).is_err(), "accepted {input}");
        }
        assert!(parse_dialog_coordinates("45N", "60S").is_err());
        assert_eq!(parse_coordinate_pair("-45S, -120W"), Ok((-45.0, -120.0)));
    }

    #[test]
    fn malformed_coordinates_cannot_fall_back_to_unrelated_numbers() {
        for input in [
            "45:60, 10",
            "45:30:60, 10",
            "45°60', 10",
            "45N, 60N",
            "45.1.2 30, 10",
            "45N garbage, 120W",
            "45°-1', 10",
            "45.5°30', 10",
            "45°30.5'10\", 10",
            "1e2, 10",
        ] {
            assert!(parse_coordinate_pair(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn split_pair_assigns_fields_using_either_hemisphere() {
        for input in ["120W, 45", "120, 45N", "120W 45", "120 45N"] {
            let (lat, lon) = split_coordinate_pair(input).unwrap();
            assert_eq!(
                parse_single_coordinate(&lat).unwrap().value,
                45.0,
                "{input}"
            );
            assert_eq!(
                parse_single_coordinate(&lon).unwrap().value.abs(),
                120.0,
                "{input}"
            );
        }
    }

    #[test]
    fn supported_decimal_clipboard_wrappers_are_preserved() {
        for input in [
            "latitude: 45.8383, longitude: -120.333",
            r#"{"lat": 45.8383, "lon": -120.333}"#,
            r#"{"lat": "45.8383", "lon": "-120.333"}"#,
            "Location is 45.8383 and -120.333.",
            "(45.8383, -120.333)",
            "[45.8383, -120.333]",
            "'45.8383', '-120.333'",
        ] {
            assert_eq!(
                parse_coordinate_pair(input),
                Ok((45.8383, -120.333)),
                "{input}"
            );
        }
    }

    #[test]
    fn incomplete_angular_coordinates_are_not_decimal_pairs() {
        for input in ["45:30", "45' 30\"", "45d 30m", "45°30'"] {
            assert!(parse_coordinate_pair(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn wrapped_directional_pairs_preserve_hemispheres() {
        for (input, expected) in [
            ("(45S, 120E)", (-45.0, 120.0)),
            ("[120W, 45N]", (45.0, -120.0)),
            ("{45S; 120W}", (-45.0, -120.0)),
        ] {
            assert_eq!(parse_coordinate_pair(input), Ok(expected), "{input}");
        }
    }

    #[test]
    fn coordinate_boundaries_and_numeric_errors_are_validated() {
        assert_eq!(parse_coordinate_pair("90S, 180E"), Ok((-90.0, 180.0)));
        assert_eq!(parse_coordinate_pair("0, 0"), Ok((0.0, 0.0)));
        for (lat, lon) in [
            ("90°0'1\"N", "180E"),
            ("90N", "180°0'1\"E"),
            ("NaN", "120"),
            ("45", "inf"),
            ("45.1.2", "120"),
            ("45°-1'", "120"),
            ("45°30'60\"", "120"),
            ("--45", "120"),
            ("45N garbage", "120W"),
            ("N45S", "120W"),
        ] {
            assert!(
                parse_dialog_coordinates(lat, lon).is_err(),
                "accepted {lat}, {lon}"
            );
        }
    }

    #[test]
    fn clipboard_fallback_never_drops_a_sign_or_splits_an_exponent() {
        for input in ["--45, 120", "45, +-120", "1e2", "1e-2", "1E2", "1e+2"] {
            assert!(parse_coordinate_pair(input).is_err(), "accepted {input}");
        }
        assert_eq!(parse_coordinate_pair("−45, −120"), Ok((-45.0, -120.0)));
        assert_eq!(parse_dialog_coordinates("−45", "−120"), Ok((-45.0, -120.0)));
    }

    #[test]
    fn seconds_units_do_not_hide_conflicting_hemispheres() {
        assert!(parse_coordinate_pair("N45d30m30S, 120E").is_err());
        assert!(parse_dialog_coordinates("N45d30m30S", "120E").is_err());
        for input in ["45d30m30s", "45d30m30 s"] {
            let parsed = parse_single_coordinate(input).unwrap();
            assert_eq!(parsed.hemisphere, None, "{input}");
            assert!((parsed.value - 45.50833333333333).abs() < 1e-10, "{input}");
        }
    }

    #[test]
    fn clipboard_fallback_rejects_malformed_direction_tokens() {
        for input in [
            "45NS, 120",
            "45SN, 120",
            "45SW, 120",
            "NS45, 120",
            "45garbage, 120",
        ] {
            assert!(parse_coordinate_pair(input).is_err(), "accepted {input}");
        }
    }
}
