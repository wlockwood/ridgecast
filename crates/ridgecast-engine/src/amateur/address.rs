//! One-line US address parsing and the canonical address key.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAddress {
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
}

/// Splits a one-line US address ending in "ST 12345" (or ZIP+4) into street, city, state and ZIP.
///
/// Returns `None` unless it ends in a ZIP and a two-letter state with at least a street and a
/// city. A comma before the city is used when present; otherwise the last street-type word
/// (optionally followed by a directional) is taken as the end of the street, and failing that
/// the final word is the city, extended backwards over common leading words of multi-word city
/// names ("New York", "Los Angeles", "Salt Lake City"). A multi-word city outside that list,
/// written without a comma after a street with no recognised suffix, is still split wrongly;
/// that is inherently ambiguous.
pub fn parse_full_address(input: &str) -> Option<ParsedAddress> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }

    let last_token = tokens.last()?.trim_matches(',');
    let is_zip = (last_token.len() == 5 && last_token.chars().all(|c| c.is_ascii_digit()))
        || (last_token.len() == 10
            && last_token.as_bytes()[5] == b'-'
            && last_token[..5].chars().all(|c| c.is_ascii_digit())
            && last_token[6..].chars().all(|c| c.is_ascii_digit()));
    if !is_zip {
        return None;
    }
    let zip = last_token.to_string();

    let state_token = tokens[tokens.len() - 2].trim_matches(',');
    if state_token.len() != 2 || !state_token.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let state = state_token.to_uppercase();

    let remaining_tokens = &tokens[..tokens.len() - 2];
    if remaining_tokens.is_empty() {
        return None;
    }
    let remaining_str = remaining_tokens.join(" ");
    let clean_remaining_str = remaining_str.trim_end_matches(',').trim();

    let (street, city) = if let Some(last_comma_idx) = clean_remaining_str.rfind(',') {
        let st = clean_remaining_str[..last_comma_idx]
            .trim()
            .trim_matches(',');
        let ct = clean_remaining_str[last_comma_idx + 1..]
            .trim()
            .trim_matches(',');
        (st.to_string(), ct.to_string())
    } else {
        const SUFFIXES: &[&str] = &[
            "AVE",
            "AVENUE",
            "ST",
            "STREET",
            "RD",
            "ROAD",
            "BLVD",
            "BOULEVARD",
            "DR",
            "DRIVE",
            "LN",
            "LANE",
            "WAY",
            "CT",
            "COURT",
            "PL",
            "PLACE",
            "CIR",
            "CIRCLE",
            "HWY",
            "HIGHWAY",
            "PKWY",
            "PARKWAY",
            "TRL",
            "TRAIL",
            "RUN",
            "PATH",
            "LOOP",
            "TER",
            "TERRACE",
            "ROW",
        ];
        const DIRECTIONALS: &[&str] = &["N", "S", "E", "W", "NE", "NW", "SE", "SW"];

        let mut suffix_idx = None;
        for (i, tok) in remaining_tokens.iter().enumerate() {
            let clean = tok.trim_matches(',').to_uppercase();
            if SUFFIXES.contains(&clean.as_str()) {
                suffix_idx = Some(i);
            }
        }

        if let Some(idx) = suffix_idx {
            let mut end_street_idx = idx;
            if idx + 1 < remaining_tokens.len() {
                let next_clean = remaining_tokens[idx + 1].trim_matches(',').to_uppercase();
                if DIRECTIONALS.contains(&next_clean.as_str()) {
                    end_street_idx = idx + 1;
                }
            }

            if end_street_idx + 1 < remaining_tokens.len() {
                let st = remaining_tokens[..=end_street_idx].join(" ");
                let ct = remaining_tokens[end_street_idx + 1..].join(" ");
                (
                    st.trim_matches(',').trim().to_string(),
                    ct.trim_matches(',').trim().to_string(),
                )
            } else {
                let st = remaining_tokens[..remaining_tokens.len() - 1].join(" ");
                let ct = remaining_tokens.last().unwrap().to_string();
                (
                    st.trim_matches(',').trim().to_string(),
                    ct.trim_matches(',').trim().to_string(),
                )
            }
        } else if remaining_tokens.len() >= 2 {
            // No comma and no street suffix: the city is the last word, extended backwards over
            // common leading words of multi-word city names ("New York", "Los Angeles"), always
            // leaving at least one token for the street.
            const CITY_PREFIXES: &[&str] = &[
                "NEW", "LOS", "LAS", "SAN", "SANTA", "SAINT", "FORT", "FT", "MOUNT", "MT", "PORT",
                "LAKE", "EL", "NORTH", "SOUTH", "EAST", "WEST", "ST", "SALT", "ANN", "GRAND",
                "BATON", "SIOUX", "COLORADO", "CORPUS", "PALM", "WINSTON", "VIRGINIA", "OKLAHOMA",
                "KANSAS", "JERSEY", "SPRING",
            ];
            let mut city_start = remaining_tokens.len() - 1;
            while city_start > 1
                && CITY_PREFIXES.contains(
                    &remaining_tokens[city_start - 1]
                        .trim_matches(',')
                        .to_uppercase()
                        .as_str(),
                )
            {
                city_start -= 1;
            }
            let st = remaining_tokens[..city_start].join(" ");
            let ct = remaining_tokens[city_start..].join(" ");
            (
                st.trim_matches(',').trim().to_string(),
                ct.trim_matches(',').trim().to_string(),
            )
        } else {
            return None;
        }
    };

    let street = street.trim_matches(',').trim().to_string();
    let city = city.trim_matches(',').trim().to_string();

    if street.is_empty() || city.is_empty() {
        return None;
    }

    Some(ParsedAddress {
        street,
        city,
        state,
        zip,
    })
}

/// Canonical key used to deduplicate addresses: whitespace collapsed and upper-cased, with a
/// `v1` prefix so the scheme can change without silently colliding with stored keys.
pub fn normalize_address(street: &str, city: &str, state: &str, zip: &str) -> String {
    fn part(value: &str) -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
    }
    format!(
        "v1|{}|{}|{}|{}",
        part(street),
        part(city),
        part(state),
        part(zip)
    )
}
